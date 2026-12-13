//! CRT compatibility extras: the integer/string/file/time parts of the C
//! runtime that the reference games import but [`crate::api`]'s `dispatch_crt`
//! does not implement yet.
//!
//! [`dispatch`] is called from `dispatch_crt` when its own table has no entry
//! for an export, so these functions share the same module classification
//! (`msvcrt`, `msvcr*`, `msvcp*`, `vcruntime*`, `ucrtbase`, `api-ms-win-crt-*`).
//! Floating-point CRT functions are intentionally absent: API thunks return a
//! single integer in RAX, while the x64 ABI returns doubles in XMM0 and takes
//! them in XMM registers, which the API call bridge does not marshal.

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::Win32;

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn read_ansi(win32: &Win32, pointer: u64) -> Option<String> {
    if pointer == 0 {
        return None;
    }
    win32.memory.read_cstring(pointer, 1 << 20).ok()
}

fn read_wide(win32: &Win32, pointer: u64, max: usize) -> Vec<u16> {
    if pointer == 0 {
        return Vec::new();
    }
    let mut units = Vec::new();
    for index in 0..max {
        let unit = win32.memory.read_u16(pointer + index as u64 * 2).unwrap_or(0);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    units
}

/// Convert a wide guest string argument to a freshly allocated ANSI copy
/// (for delegating wide CRT wrappers onto their ANSI arms).
fn wide_arg_to_ansi(win32: &mut Win32, pointer: u64) -> Option<u64> {
    if pointer == 0 {
        return None;
    }
    let units = wide_units(win32, pointer, 1 << 20);
    let text = String::from_utf16_lossy(&units);
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    let written = alloc_bytes(win32, &bytes);
    (written != 0).then_some(written)
}

fn wide_units(win32: &Win32, pointer: u64, max: usize) -> Vec<u16> {
    read_wide(win32, pointer, max)
}

fn write_wide(win32: &mut Win32, pointer: u64, units: &[u16]) -> bool {
    if pointer == 0 {
        return false;
    }
    for (index, unit) in units.iter().enumerate() {
        if win32.memory.write_u16(pointer + index as u64 * 2, *unit).is_err() {
            return false;
        }
    }
    true
}

fn alloc_bytes(win32: &mut Win32, bytes: &[u8]) -> u64 {
    let handle = win32.heap.default_handle();
    match win32.heap.alloc(handle, bytes.len().max(1) as u64) {
        Ok(pointer) => {
            let _ = win32.memory.write(pointer, bytes);
            pointer
        }
        Err(_) => 0,
    }
}

fn set_errno(win32: &mut Win32, code: u32) {
    if let Some(pointer) = win32.dispatch("msvcrt.dll", "errno", &[]) {
        if pointer != 0 {
            let _ = win32.memory.write_u32(pointer, code);
        }
    }
}

/// Parse a C integer literal. Returns the value and the byte offset just past
/// the parsed text (which may be 0 when nothing was consumed).
fn parse_integer(text: &str, base: u32, signed: bool) -> (i64, usize) {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let start = index;
    let mut negative = false;
    if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
        negative = bytes[index] == b'-';
        index += 1;
    }
    let mut radix = base;
    if radix == 0 {
        radix = if index + 1 < bytes.len()
            && bytes[index] == b'0'
            && matches!(bytes[index + 1], b'x' | b'X')
        {
            index += 2;
            16
        } else if index < bytes.len() && bytes[index] == b'0' {
            8
        } else {
            10
        };
    } else if radix == 16
        && index + 1 < bytes.len()
        && bytes[index] == b'0'
        && matches!(bytes[index + 1], b'x' | b'X')
    {
        index += 2;
    }
    if !(2..=36).contains(&radix) {
        return (0, start);
    }
    let digits_start = index;
    let mut value: i128 = 0;
    while index < bytes.len() {
        let digit = match bytes[index] {
            b'0'..=b'9' => u32::from(bytes[index] - b'0'),
            b'a'..=b'z' => u32::from(bytes[index] - b'a') + 10,
            b'A'..=b'Z' => u32::from(bytes[index] - b'A') + 10,
            _ => break,
        };
        if digit >= radix {
            break;
        }
        value = value.saturating_mul(i128::from(radix)).saturating_add(i128::from(digit));
        index += 1;
    }
    if index == digits_start {
        return (0, start);
    }
    if negative {
        value = -value;
    }
    let value = if signed {
        value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    } else {
        value.clamp(0, i128::from(u64::MAX)) as u64 as i64
    };
    (value, index)
}

fn write_endptr(win32: &mut Win32, endptr: u64, source: u64, consumed: usize) {
    if endptr != 0 {
        let value = source + consumed as u64;
        let arch = win32.arch();
        let _ = match arch {
            nexarch_common::GuestArch::X64 => win32.memory.write_u64(endptr, value),
            nexarch_common::GuestArch::X86 => win32.memory.write_u32(endptr, value as u32),
        };
    }
}

/// Format an unsigned magnitude in `radix` the way MSVC's `_itoa` family
/// does (lowercase digits beyond 9, optional leading '-').
fn format_integer(mut value: u64, radix: u32, negative: bool) -> String {
    if !(2..=36).contains(&radix) {
        return String::new();
    }
    let mut digits = Vec::new();
    if value == 0 {
        digits.push(b'0');
    }
    while value != 0 {
        let digit = (value % u64::from(radix)) as u8;
        digits.push(if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        });
        value /= u64::from(radix);
    }
    digits.reverse();
    let sign = if negative { "-" } else { "" };
    format!("{sign}{}", String::from_utf8_lossy(&digits))
}

fn ascii_lower(unit: u16) -> u16 {
    if (u16::from(b'A')..=u16::from(b'Z')).contains(&unit) {
        unit + 32
    } else {
        unit
    }
}

fn wide_compare(a: &[u16], b: &[u16], ignore_case: bool, limit: usize) -> std::cmp::Ordering {
    let count = limit.min(a.len()).min(b.len());
    for index in 0..count {
        let (left, right) = if ignore_case {
            (ascii_lower(a[index]), ascii_lower(b[index]))
        } else {
            (a[index], b[index])
        };
        match left.cmp(&right) {
            std::cmp::Ordering::Equal => {}
            other => return other,
        }
    }
    a.len().min(limit).cmp(&b.len().min(limit))
}

fn ansi_compare(a: &str, b: &str, ignore_case: bool, limit: usize) -> std::cmp::Ordering {
    let left: Vec<u8> = a.bytes().take(limit).collect();
    let right: Vec<u8> = b.bytes().take(limit).collect();
    if ignore_case {
        left.iter()
            .map(u8::to_ascii_lowercase)
            .collect::<Vec<_>>()
            .cmp(&right.iter().map(u8::to_ascii_lowercase).collect::<Vec<_>>())
    } else {
        left.cmp(&right)
    }
}

/// MSVC `struct tm` is nine 32-bit ints.
fn read_tm(win32: &Win32, pointer: u64) -> [i32; 9] {
    let mut fields = [0i32; 9];
    for (index, field) in fields.iter_mut().enumerate() {
        *field = win32.memory.read_u32(pointer + index as u64 * 4).unwrap_or(0) as i32;
    }
    fields
}

fn write_tm(win32: &mut Win32, pointer: u64, fields: [i32; 9]) -> bool {
    if pointer == 0 {
        return false;
    }
    for (index, field) in fields.iter().enumerate() {
        if win32
            .memory
            .write_u32(pointer + index as u64 * 4, *field as u32)
            .is_err()
        {
            return false;
        }
    }
    true
}

fn unix_to_tm(seconds: i64) -> [i32; 9] {
    let days = seconds.div_euclid(86_400);
    let remainder = seconds.rem_euclid(86_400);
    let (year, month, day) = crate::k32extra::civil_from_days(days);
    let year_start = crate::k32extra::days_from_civil(year, 1, 1);
    [
        (remainder % 60) as i32,
        ((remainder % 3600) / 60) as i32,
        (remainder / 3600) as i32,
        day as i32,
        (month - 1) as i32,
        (year - 1900) as i32,
        ((days + 4).rem_euclid(7)) as i32,
        (days - year_start) as i32,
        0,
    ]
}

fn tm_to_unix(fields: &[i32; 9]) -> i64 {
    let days = crate::k32extra::days_from_civil(
        i64::from(fields[5]) + 1900,
        i64::from(fields[4]) + 1,
        i64::from(fields[3]),
    );
    days * 86_400
        + i64::from(fields[2]) * 3600
        + i64::from(fields[1]) * 60
        + i64::from(fields[0])
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

fn time_buffer(win32: &mut Win32) -> u64 {
    if win32.k32.time_buffer == 0 {
        if let Ok(pointer) = win32
            .memory
            .allocate(64, nexarch_common::Protect::ReadWrite)
        {
            win32.k32.time_buffer = pointer;
        }
    }
    win32.k32.time_buffer
}

/// Read a guest pointer-sized value.
fn read_ptr(win32: &Win32, address: u64) -> u64 {
    match win32.arch() {
        nexarch_common::GuestArch::X64 => win32.memory.read_u64(address).unwrap_or(0),
        nexarch_common::GuestArch::X86 => u64::from(win32.memory.read_u32(address).unwrap_or(0)),
    }
}

/// Write a short NUL-terminated string into the CRT scratch area and return
/// its guest address.
fn write_scratch_string(win32: &mut Win32, offset: u64, text: &str) -> u64 {
    let address = win32.crt_scratch + offset;
    let mut bytes = text.as_bytes().to_vec();
    bytes.truncate(63);
    bytes.push(0);
    let _ = win32.memory.write(address, &bytes);
    address
}

/// Build the `char**`/`wchar_t**` environment array from the Win32
/// environment and publish it through `_environ`/`_wenviron`.
/// Public wrapper so `userenv` can reuse the CRT environment block builder.
pub(crate) fn build_environment_block_pub(win32: &mut Win32, wide: bool) -> u64 {
    build_environment_block(win32, wide)
}

fn build_environment_block(win32: &mut Win32, wide: bool) -> u64 {
    if win32.crt_scratch == 0 {
        return 0;
    }
    let x64 = win32.arch() == nexarch_common::GuestArch::X64;
    let pointer = if x64 { 8u64 } else { 4 };
    let (slot, array_offset, strings_offset) = if wide {
        (0x330u64, 0x6000u64, 0xa000u64)
    } else {
        (0x328, 0x5000, 0x8000)
    };
    let array = win32.crt_scratch + array_offset;
    let mut cursor = win32.crt_scratch + strings_offset;
    let end = win32.crt_scratch + 0x1_0000;
    let entries: Vec<(String, String)> = win32
        .env
        .vars()
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut index = 0u64;
    for (name, value) in entries {
        let text = format!("{name}={value}");
        let bytes: Vec<u8> = if wide {
            text.encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect()
        } else {
            let mut bytes = text.into_bytes();
            bytes.push(0);
            bytes
        };
        if index >= 512 || cursor + bytes.len() as u64 >= end {
            break;
        }
        let _ = win32.memory.write(cursor, &bytes);
        if x64 {
            let _ = win32.memory.write_u64(array + index * pointer, cursor);
        } else {
            let _ = win32
                .memory
                .write_u32(array + index * pointer, cursor as u32);
        }
        cursor += bytes.len() as u64;
        index += 1;
    }
    if x64 {
        let _ = win32.memory.write_u64(array + index * pointer, 0);
        let _ = win32.memory.write_u64(win32.crt_scratch + slot, array);
    } else {
        let _ = win32.memory.write_u32(array + index * pointer, 0);
        let _ = win32
            .memory
            .write_u32(win32.crt_scratch + slot, array as u32);
    }
    array
}

/// Outcome of decoding one UTF-8 sequence.
enum Utf8Step {
    Invalid,
    Incomplete,
    Unit(u16, u64),
}

fn decode_utf8(win32: &Win32, pointer: u64, available: usize) -> Utf8Step {
    if available == 0 {
        return Utf8Step::Incomplete;
    }
    let first = win32.memory.read_u8(pointer).unwrap_or(0);
    if first == 0 {
        return Utf8Step::Unit(0, 1);
    }
    if first < 0x80 {
        return Utf8Step::Unit(u16::from(first), 1);
    }
    let (extra, mut value): (usize, u32) = if first & 0xe0 == 0xc0 {
        (1, u32::from(first & 0x1f))
    } else if first & 0xf0 == 0xe0 {
        (2, u32::from(first & 0x0f))
    } else if first & 0xf8 == 0xf0 {
        (3, u32::from(first & 0x07))
    } else {
        return Utf8Step::Invalid;
    };
    if available < extra + 1 {
        return Utf8Step::Incomplete;
    }
    for index in 0..extra {
        let byte = win32
            .memory
            .read_u8(pointer + 1 + index as u64)
            .unwrap_or(0);
        if byte & 0xc0 != 0x80 {
            return Utf8Step::Invalid;
        }
        value = (value << 6) | u32::from(byte & 0x3f);
    }
    Utf8Step::Unit(if value > 0xffff { 0xfffd } else { value as u16 }, extra as u64 + 1)
}

const WEEKDAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const WEEKDAY_ABBR: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTH_NAMES: [&str; 12] = [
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
const MONTH_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// C-locale `strftime` over an MSVC `struct tm`.
fn format_time(fields: &[i32; 9], format: &str) -> String {
    let mut out = String::new();
    let bytes = format.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            out.push(bytes[index] as char);
            index += 1;
            continue;
        }
        index += 1;
        if index >= bytes.len() {
            out.push('%');
            break;
        }
        let mut no_pad = false;
        if bytes[index] == b'#' {
            no_pad = true;
            index += 1;
        }
        if index >= bytes.len() {
            out.push('%');
            break;
        }
        let spec = bytes[index] as char;
        index += 1;
        let second = fields[0];
        let minute = fields[1];
        let hour = fields[2];
        let day = fields[3];
        let month = fields[4].clamp(0, 11) as usize;
        let year = fields[5] + 1900;
        let weekday = fields[6].rem_euclid(7) as usize;
        let yday = fields[7];
        let value = match spec {
            'a' => WEEKDAY_ABBR[weekday].to_owned(),
            'A' => WEEKDAY_NAMES[weekday].to_owned(),
            'b' => MONTH_ABBR[month].to_owned(),
            'B' => MONTH_NAMES[month].to_owned(),
            'c' => format_time(fields, "%a %b %d %H:%M:%S %Y"),
            'd' => format!("{day:02}"),
            'e' => format!("{day:2}"),
            'H' => format!("{hour:02}"),
            'I' => format!("{:02}", if hour % 12 == 0 { 12 } else { hour % 12 }),
            'j' => format!("{:03}", yday + 1),
            'm' => format!("{:02}", month + 1),
            'M' => format!("{minute:02}"),
            'p' => if hour < 12 { "AM" } else { "PM" }.to_owned(),
            'S' => format!("{second:02}"),
            'U' => format!("{:02}", (yday + 7 - fields[6]) / 7),
            'w' => format!("{weekday}"),
            'W' => format!("{:02}", (yday + 7 - (fields[6] + 6).rem_euclid(7)) / 7),
            'x' => format_time(fields, "%m/%d/%y"),
            'X' => format_time(fields, "%H:%M:%S"),
            'y' => format!("{:02}", year.rem_euclid(100)),
            'Y' => format!("{year}"),
            'z' => "+0000".to_owned(),
            'Z' => "UTC".to_owned(),
            '%' => "%".to_owned(),
            other => {
                out.push('%');
                out.push(other);
                continue;
            }
        };
        if no_pad && value.chars().all(|ch| ch.is_ascii_digit()) {
            let trimmed = value.trim_start_matches('0');
            out.push_str(if trimmed.is_empty() { "0" } else { trimmed });
        } else {
            out.push_str(&value);
        }
    }
    out
}

/// Fill and return the C-locale `struct lconv` in the CRT scratch area.
/// Build a guest array of pointers to the given names (the `_Getdays` /
/// `_Getmonths` / `_Gettnames` internal tables), ANSI or wide.
fn locale_name_table(win32: &mut Win32, names: &[&str], wide: bool) -> u64 {
    let pointer = if win32.arch() == GuestArch::X64 { 8u64 } else { 4 };
    let mut table = Vec::with_capacity((names.len() + 1) as usize * pointer as usize);
    for name in names {
        let addr = if wide {
            let mut bytes = Vec::new();
            for unit in name.encode_utf16().chain(std::iter::once(0)) {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            alloc_bytes(win32, &bytes)
        } else {
            let mut bytes = name.as_bytes().to_vec();
            bytes.push(0);
            alloc_bytes(win32, &bytes)
        };
        if pointer == 8 {
            table.extend_from_slice(&addr.to_le_bytes());
        } else {
            table.extend_from_slice(&(addr as u32).to_le_bytes());
        }
    }
    if pointer == 8 {
        table.extend_from_slice(&0u64.to_le_bytes());
    } else {
        table.extend_from_slice(&0u32.to_le_bytes());
    }
    alloc_bytes(win32, &table)
}

fn localeconv_address(win32: &mut Win32) -> u64 {
    if win32.crt_scratch == 0 {
        return 0;
    }
    let base = win32.crt_scratch + 0x900;
    let pointer = if win32.arch() == GuestArch::X64 { 8u64 } else { 4 };
    let decimal = write_scratch_string(win32, 0x9c0, ".");
    let thousands = write_scratch_string(win32, 0x9c8, ",");
    let empty = write_scratch_string(win32, 0x9d0, "");
    let currency = write_scratch_string(win32, 0x9d8, "USD");
    let fields = [
        decimal, thousands, empty, currency, currency, decimal, thousands, empty, empty, empty,
    ];
    for (index, value) in fields.iter().enumerate() {
        if pointer == 8 {
            let _ = win32.memory.write_u64(base + index as u64 * 8, *value);
        } else {
            let _ = win32
                .memory
                .write_u32(base + index as u64 * 4, *value as u32);
        }
    }
    let chars = [b'.', b'.', b'1', b'0', b'1', b'0', b'1', b'1', b'1', b'0', b'1', b'0', b'1', b'1'];
    let _ = win32.memory.write(base + 10 * pointer, &chars);
    base
}

/// Glob match (`*`/`?`, ASCII case-insensitive) for CRT find-first masks.
fn crt_wildcard_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni, mut star, mut retry) = (0usize, 0usize, usize::MAX, 0usize);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].eq_ignore_ascii_case(&n[ni])) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            retry = ni;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            retry += 1;
            ni = retry;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

type CrtFindEntry = (String, u32, u64, std::time::SystemTime);

/// Enumerate a CRT find-first pattern through the sandbox (same model as
/// the Win32 `FindFirstFile` path in `api.rs`).
fn crt_collect_find_entries(
    win32: &Win32,
    pattern: &str,
) -> std::collections::VecDeque<CrtFindEntry> {
    let (dir_guest, mask) = match pattern.rfind(['\\', '/']) {
        Some(index) => (
            format!("{}\\", &pattern[..index]),
            pattern[index + 1..].to_owned(),
        ),
        None => ("C:\\".to_owned(), pattern.to_owned()),
    };
    let mut entries: Vec<CrtFindEntry> = Vec::new();
    if let Ok(resolved) = win32.files.policy().resolve(&dir_guest) {
        if let Ok(read_dir) = std::fs::read_dir(&resolved.host_path) {
            for entry in read_dir.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !crt_wildcard_match(&mask, &name) {
                    continue;
                }
                let metadata = entry.metadata().ok();
                let is_dir = metadata.as_ref().is_some_and(|m| m.is_dir());
                let size = metadata.as_ref().map_or(0, |m| m.len());
                let modified = metadata
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                entries.push((name, if is_dir { 0x10 } else { 0x20 }, size, modified));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.into_iter().collect()
}

/// Write one CRT `_finddata` record. Layouts: 0 = `_finddata32i64`
/// (i32 times, i64 size, name at +24), 1 = `_finddata64` (i64 times/size,
/// name at +40), 2 = `_finddata64i32` (i64 times, i32 size, name at +40).
fn crt_write_find_data(
    win32: &mut Win32,
    ptr: u64,
    entry: &CrtFindEntry,
    layout: u8,
) -> bool {
    if ptr == 0 {
        return false;
    }
    let (name, attrs, size, modified) = entry;
    let total = if layout == 0 { 284 } else { 300 };
    let mut bytes = vec![0u8; total];
    bytes[0..4].copy_from_slice(&attrs.to_le_bytes());
    let unix = modified
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    let filetime = (unix.0 + 11_644_473_600) * 10_000_000 + u64::from(unix.1) / 100;
    let name_at = match layout {
        0 => {
            let t32 = unix.0 as u32;
            for off in [4usize, 8, 12] {
                bytes[off..off + 4].copy_from_slice(&t32.to_le_bytes());
            }
            bytes[16..24].copy_from_slice(&size.to_le_bytes());
            24usize
        }
        1 => {
            for off in [8usize, 16, 24] {
                bytes[off..off + 8].copy_from_slice(&filetime.to_le_bytes());
            }
            bytes[32..40].copy_from_slice(&size.to_le_bytes());
            40usize
        }
        _ => {
            for off in [8usize, 16, 24] {
                bytes[off..off + 8].copy_from_slice(&filetime.to_le_bytes());
            }
            bytes[32..36].copy_from_slice(&(*size as u32).to_le_bytes());
            40usize
        }
    };
    let raw = name.as_bytes();
    let n = raw.len().min(259);
    bytes[name_at..name_at + n].copy_from_slice(&raw[..n]);
    win32.memory.write(ptr, &bytes).is_ok()
}

/// Split a composed path into drive/dir/name/ext (CRT `_splitpath` rules).
fn split_path(path: &str) -> (String, String, String, String) {
    let (drive, rest) = if path.len() >= 2 && path.as_bytes()[1] == b':' {
        (path[..2].to_owned(), &path[2..])
    } else {
        (String::new(), path)
    };
    let (dir, file) = match rest.rfind(['\\', '/']) {
        Some(at) => (rest[..=at].to_owned(), rest[at + 1..].to_owned()),
        None => (String::new(), rest.to_owned()),
    };
    let (name, ext) = match file.rfind('.') {
        Some(at) if at > 0 => (file[..at].to_owned(), file[at..].to_owned()),
        _ => (file.to_owned(), String::new()),
    };
    (drive, dir, name, ext)
}

/// One CRT compatibility export, or `None` when the name is not handled here.
#[allow(clippy::too_many_lines)]
pub fn dispatch(win32: &mut Win32, key: &str, args: &[u64]) -> Option<u64> {
    let value = match key {
        "initialize_narrow_environment" | "initialize_wide_environment" => {
            let _ = build_environment_block(win32, key == "initialize_wide_environment");
            0
        }
        "get_initial_narrow_environment" => build_environment_block(win32, false),
        "get_initial_wide_environment" => build_environment_block(win32, true),
        "getmainargs" => {
            // __getmainargs(int* argc, char*** argv, char*** envp, int expand, void* startup)
            let _ = win32.crt_configure_argv(false);
            let environment = build_environment_block(win32, false);
            let ptr_size = if win32.arch() == GuestArch::X64 { 8 } else { 4 };
            let write = |win32: &mut Win32, at: u64, value: u64| {
                if at != 0 {
                    if ptr_size == 8 {
                        let _ = win32.memory.write_u64(at, value);
                    } else {
                        let _ = win32.memory.write_u32(at, value as u32);
                    }
                }
            };
            let arg_count = win32.memory.read_u32(win32.crt_scratch + 0x300).unwrap_or(0);
            let arg_vector = read_ptr(win32, win32.crt_scratch + 0x308);
            if arg(args, 0) != 0 {
                let _ = win32.memory.write_u32(arg(args, 0), arg_count);
            }
            write(win32, arg(args, 1), arg_vector);
            write(win32, arg(args, 2), environment);
            0
        }
        "crt_atexit" | "atexit" => {
            win32.crt.exit_functions.push(arg(args, 0));
            0
        }
        "initialize_onexit_table" => {
            if arg(args, 0) != 0 {
                let _ = win32.memory.write(arg(args, 0), &[0u8; 24]);
            }
            0
        }
        "register_onexit_function" => {
            win32.crt.exit_functions.push(arg(args, 1));
            0
        }
        "execute_onexit_table" => 0,
        "set_invalid_parameter_handler" => {
            let old = win32.crt.invalid_parameter_handler;
            win32.crt.invalid_parameter_handler = arg(args, 0);
            old
        }
        "set_abort_behavior" => {
            let old = win32.crt.abort_behavior;
            let flags = arg(args, 0) as u32;
            let mask = arg(args, 1) as u32;
            win32.crt.abort_behavior = (old & !mask) | (flags & mask);
            u64::from(old)
        }
        "set_new_mode" => {
            let old = win32.crt.new_mode;
            win32.crt.new_mode = arg(args, 0) as u32;
            u64::from(old)
        }
        "setlocale" => {
            let requested = arg(args, 1);
            if requested == 0 {
                let current = if win32.crt.locale.is_empty() {
                    "C".to_owned()
                } else {
                    win32.crt.locale.clone()
                };
                return Some(write_scratch_string(win32, 0x3a0, &current));
            }
            let requested = read_ansi(win32, requested).unwrap_or_default();
            let resolved = if requested.is_empty() {
                "English_United States.1252".to_owned()
            } else if requested.eq_ignore_ascii_case("c") {
                "C".to_owned()
            } else {
                requested
            };
            win32.crt.locale.clone_from(&resolved);
            write_scratch_string(win32, 0x3a0, &resolved)
        }
        "tzset" => {
            let _ = win32.memory.write_u32(win32.crt_scratch + 0x340, 0);
            let _ = win32.memory.write_u32(win32.crt_scratch + 0x348, 0);
            let utc = write_scratch_string(win32, 0x3c0, "UTC");
            let utc2 = write_scratch_string(win32, 0x3c8, "UTC");
            let ptr_size = if win32.arch() == GuestArch::X64 { 8 } else { 4 };
            if ptr_size == 8 {
                let _ = win32.memory.write_u64(win32.crt_scratch + 0x3e0, utc);
                let _ = win32.memory.write_u64(win32.crt_scratch + 0x3e8, utc2);
            } else {
                let _ = win32.memory.write_u32(win32.crt_scratch + 0x3e0, utc as u32);
                let _ = win32.memory.write_u32(win32.crt_scratch + 0x3e4, utc2 as u32);
            }
            0
        }
        "signal" => {
            let number = arg(args, 0) as u32;
            let handler = arg(args, 1);
            win32.crt.signal_handlers.insert(number, handler).unwrap_or(0)
        }
        "raise" => {
            // Deliver a signal: a guest handler (address above the
            // SIG_DFL/SIG_IGN sentinels) is queued for the session to invoke,
            // because C code re-entry belongs to the session layer. SIG_IGN
            // and the default disposition report success here; the fatal
            // defaults (SIGABRT et al.) are approximated as delivered.
            let sig = arg(args, 0) as u32;
            if sig == 0 || sig > 22 {
                set_errno(win32, 22); // EINVAL
                u64::MAX
            } else {
                match win32.crt.signal_handlers.get(&sig).copied() {
                    Some(handler) if handler > 1 => {
                        win32.crt.pending_signals.push_back(sig);
                        0
                    }
                    _ => 0,
                }
            }
        }
        "lock_file" | "unlock_file" | "umask" => 0,
        "mbstrlen" => {
            // Count multibyte characters (UTF-8 code points) up to the NUL.
            let text = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            u64::try_from(text.chars().count()).unwrap_or(u64::MAX)
        }
        "heapmin" => 0, // _HEAPOK: the emulated heap needs no compaction.
        "mbrtowc" | "mbrlen" => {
            // mbrtowc(pwc, s, n, ps) / mbrlen(s, n, ps)
            let (pwc, src, count) = if key == "mbrlen" {
                (0, arg(args, 0), arg(args, 1))
            } else {
                (arg(args, 0), arg(args, 1), arg(args, 2))
            };
            if src == 0 {
                return Some(0);
            }
            match decode_utf8(win32, src, count as usize) {
                Utf8Step::Invalid => u64::MAX,
                Utf8Step::Incomplete => (-2i64) as u64,
                Utf8Step::Unit(unit, used) => {
                    if pwc != 0 {
                        let _ = win32.memory.write_u16(pwc, unit);
                    }
                    if unit == 0 { 0 } else { used }
                }
            }
        }
        "wcrtomb" => {
            let dst = arg(args, 0);
            let unit = arg(args, 1) as u16;
            if dst == 0 {
                1
            } else if unit == 0 {
                let _ = win32.memory.write_u8(dst, 0);
                1
            } else {
                let text = char::from_u32(u32::from(unit))
                    .unwrap_or('\u{fffd}')
                    .to_string();
                let bytes = text.into_bytes();
                let _ = win32.memory.write(dst, &bytes);
                bytes.len() as u64
            }
        }
        "putenv" => {
            let text = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            if let Some((name, value)) = text.split_once('=') {
                if value.is_empty() {
                    win32.env.remove(name);
                } else {
                    win32.env.set(name, value);
                }
                let _ = build_environment_block(win32, false);
                0
            } else {
                u64::MAX
            }
        }
        "ftime64" | "ftime32" => {
            let pointer = arg(args, 0);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            if pointer != 0 {
                if key == "ftime64" {
                    let _ = win32.memory.write_u64(pointer, now.as_secs());
                } else {
                    let _ = win32.memory.write_u32(pointer, now.as_secs() as u32);
                }
                let millis = (now.subsec_millis() & 0xffff) as u16;
                let _ = win32.memory.write_u16(pointer + 8, millis);
                let _ = win32.memory.write_u16(pointer + 10, 0);
                let _ = win32.memory.write_u16(pointer + 12, 0);
            }
            0
        }
        "strftime" => {
            let dest = arg(args, 0);
            let capacity = arg(args, 1) as usize;
            let format = read_ansi(win32, arg(args, 2)).unwrap_or_default();
            let fields = read_tm(win32, arg(args, 3));
            let text = format_time(&fields, &format);
            let bytes = text.as_bytes();
            if dest == 0 || bytes.len() + 1 > capacity {
                0
            } else {
                let _ = win32.memory.write(dest, bytes);
                let _ = win32.memory.write_u8(dest + bytes.len() as u64, 0);
                bytes.len() as u64
            }
        }
        "wcsftime" => {
            let dest = arg(args, 0);
            let capacity = arg(args, 1) as usize;
            let format_units = wide_units(win32, arg(args, 2), 1 << 20);
            let format = String::from_utf16_lossy(&format_units);
            let fields = read_tm(win32, arg(args, 3));
            let text = format_time(&fields, &format);
            let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            if dest == 0 || units.len() > capacity {
                0
            } else {
                let mut bytes = Vec::with_capacity(units.len() * 2);
                for unit in &units {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                let _ = win32.memory.write(dest, &bytes);
                (units.len() - 1) as u64
            }
        }
        "localeconv" => localeconv_address(win32),
        "initialize_lconv_for_unsigned_char" | "lconv_init" => 0,
        // Internal locale accessors: C-locale values in CRT scratch.
        "lc_codepage_func" | "_lc_codepage_func" | "__lc_codepage_func" => {
            if win32.crt_scratch == 0 {
                0
            } else {
                let slot = win32.crt_scratch + 0xa10;
                let _ = win32.memory.write_u32(slot, 0);
                slot
            }
        }
        "lc_collate_cp_func" | "_lc_collate_cp_func" | "__lc_collate_cp_func" => {
            if win32.crt_scratch == 0 {
                0
            } else {
                let slot = win32.crt_scratch + 0xa14;
                let _ = win32.memory.write_u32(slot, 0);
                slot
            }
        }
        "lc_locale_name_func" | "_lc_locale_name_func" | "__lc_locale_name_func" => {
            if win32.crt_scratch == 0 {
                0
            } else {
                let slot = win32.crt_scratch + 0xa18;
                let text = write_scratch_string(win32, 0xa20, "C");
                if win32.arch() == GuestArch::X64 {
                    let _ = win32.memory.write_u64(slot, text);
                } else {
                    let _ = win32.memory.write_u32(slot, text as u32);
                }
                slot
            }
        }
        "mb_cur_max_func" | "_mb_cur_max_func" | "__mb_cur_max_func" => {
            if win32.crt_scratch == 0 {
                0
            } else {
                let slot = win32.crt_scratch + 0xa28;
                let _ = win32.memory.write_u32(slot, 1);
                slot
            }
        }
        "pctype_func" | "_pctype_func" | "__pctype_func" => {
            if win32.crt_scratch == 0 {
                0
            } else {
                // MSVC _ctype flags: UPPER 0x01, LOWER 0x02, DIGIT 0x04,
                // SPACE 0x08, PUNCT 0x10, CONTROL 0x20, BLANK 0x40,
                // ALPHA 0x80 (C locale).
                let table = win32.crt_scratch + 0xa80;
                let mut flags = [0u8; 256];
                for (slot, flag) in flags.iter_mut().enumerate() {
                    let b = slot as u8;
                    let mut value = 0u8;
                    if b.is_ascii_uppercase() {
                        value |= 0x01 | 0x80;
                    }
                    if b.is_ascii_lowercase() {
                        value |= 0x02 | 0x80;
                    }
                    if b.is_ascii_digit() {
                        value |= 0x04;
                    }
                    if matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
                        value |= 0x08;
                    }
                    if b == b' ' || b == b'\t' {
                        value |= 0x40;
                    }
                    if b.is_ascii_punctuation() {
                        value |= 0x10;
                    }
                    if b.is_ascii_control() {
                        value |= 0x20;
                    }
                    *flag = value;
                }
                let _ = win32.memory.write(table, &flags);
                table
            }
        }
        "lock_locales" | "_lock_locales" | "unlock_locales" | "_unlock_locales" => 0,
        "getdays" | "_getdays" => locale_name_table(win32, &WEEKDAY_NAMES, false),
        "w_getdays" | "_w_getdays" => locale_name_table(win32, &WEEKDAY_NAMES, true),
        "getmonths" | "_getmonths" => locale_name_table(win32, &MONTH_NAMES, false),
        "w_getmonths" | "_w_getmonths" => locale_name_table(win32, &MONTH_NAMES, true),
        "gettnames" | "_gettnames" => locale_name_table(win32, &["UTC", "UTC"], false),
        "w_gettnames" | "_w_gettnames" => locale_name_table(win32, &["UTC", "UTC"], true),
        "amsg_exit" => 0,
        "getpid" => u64::from(win32.process_id),
        "putch" => {
            let byte = (arg(args, 0) & 0xff) as u8;
            let stream = win32.crt_std_stream(1);
            let _ = win32.crt_stream_write(stream, &[byte]);
            u64::from(byte)
        }
        "getch" | "getche" => {
            let stream = win32.crt_std_stream(0);
            match win32.crt_stream_read_byte(stream) {
                Some(byte) => u64::from(byte),
                None => u64::MAX,
            }
        }
        "getwch" | "getwche" => {
            // Decode one UTF-8 code point from stdin; _getwche echoes it.
            let stream = win32.crt_std_stream(0);
            let Some(first) = win32.crt_stream_read_byte(stream) else {
                return Some(u64::MAX); // WEOF
            };
            let unit: u32 = if first < 0x80 {
                u32::from(first)
            } else {
                let extra = if first >= 0xf0 {
                    3
                } else if first >= 0xe0 {
                    2
                } else if first >= 0xc0 {
                    1
                } else {
                    0
                };
                let mut codepoint = u32::from(first & (0x7f >> (extra + 1)));
                let mut valid = extra > 0;
                for _ in 0..extra {
                    match win32.crt_stream_read_byte(stream) {
                        Some(byte) if byte & 0xc0 == 0x80 => {
                            codepoint = (codepoint << 6) | u32::from(byte & 0x3f);
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid { codepoint } else { 0xfffd }
            };
            if key == "getwche" {
                if let Some(ch) = char::from_u32(unit) {
                    let mut buf = [0u8; 4];
                    let bytes = ch.encode_utf8(&mut buf).as_bytes().to_vec();
                    let _ = win32.crt_stream_write(win32.crt_std_stream(1), &bytes);
                }
            }
            u64::from(unit)
        }
        "putwch" => {
            let wc = arg(args, 0) as u32;
            let ch = char::from_u32(wc).unwrap_or('\u{fffd}');
            let mut buf = [0u8; 4];
            let bytes = ch.encode_utf8(&mut buf).as_bytes().to_vec();
            let _ = win32.crt_stream_write(win32.crt_std_stream(1), &bytes);
            u64::from(wc)
        }
        "ungetch" => {
            let byte = (arg(args, 0) & 0xff) as u8;
            win32.crt_stream_unread_byte(win32.crt_std_stream(0), byte);
            u64::from(byte)
        }
        "ungetwch" => {
            let wc = arg(args, 0) as u32;
            let ch = char::from_u32(wc).unwrap_or('\u{fffd}');
            let mut buf = [0u8; 4];
            let bytes = ch.encode_utf8(&mut buf).as_bytes().to_vec();
            for byte in bytes.iter().rev() {
                win32.crt_stream_unread_byte(win32.crt_std_stream(0), *byte);
            }
            u64::from(wc)
        }
        "getenv" => {
            let name = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            match win32.env.get(&name).map(str::to_owned) {
                Some(value) => {
                    if win32.k32.getenv_buffer == 0 {
                        win32.k32.getenv_buffer =
                            alloc_bytes(win32, &[0u8; 4096]);
                    }
                    let buffer = win32.k32.getenv_buffer;
                    let mut bytes = value.as_bytes().to_vec();
                    bytes.truncate(4095);
                    bytes.push(0);
                    if buffer != 0 {
                        let _ = win32.memory.write(buffer, &bytes);
                    }
                    buffer
                }
                None => 0,
            }
        }
        "wgetenv" => {
            let name = String::from_utf16_lossy(&wide_units(win32, arg(args, 0), 1 << 20));
            match win32.env.get(&name).map(str::to_owned) {
                Some(value) => {
                    if win32.k32.getenv_buffer == 0 {
                        win32.k32.getenv_buffer = alloc_bytes(win32, &[0u8; 8192]);
                    }
                    let buffer = win32.k32.getenv_buffer;
                    let mut units: Vec<u16> = value.encode_utf16().take(4095).collect();
                    units.push(0);
                    if buffer != 0 {
                        let _ = write_wide(win32, buffer, &units);
                    }
                    buffer
                }
                None => 0,
            }
        }
        "atoi" => {
            let text = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let (value, _) = parse_integer(&text, 10, true);
            u64::from(value as i32 as u32)
        }
        "atol" => {
            let text = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let (value, _) = parse_integer(&text, 10, true);
            u64::from(value as i32 as u32)
        }
        "atoi64" => {
            let text = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            parse_integer(&text, 10, true).0 as u64
        }
        "atoll" => {
            let text = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            parse_integer(&text, 10, true).0 as u64
        }
        "atof" => {
            let text = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let value = crate::crtprintf::parse_c_double(text.as_bytes())
                .map_or(0.0, |(value, _)| value);
            win32.set_float_return(crate::api::FloatReturn::F64(value));
            0
        }
        "strtod" => {
            let source = arg(args, 0);
            let text = read_ansi(win32, source).unwrap_or_default();
            let trimmed = text.trim_start();
            let leading = text.len() - trimmed.len();
            match crate::crtprintf::parse_c_double(trimmed.as_bytes()) {
                Some((value, used)) => {
                    write_endptr(win32, arg(args, 1), source, leading + used);
                    win32.set_float_return(crate::api::FloatReturn::F64(value));
                }
                None => write_endptr(win32, arg(args, 1), source, 0),
            }
            0
        }
        "strtof" => {
            let source = arg(args, 0);
            let text = read_ansi(win32, source).unwrap_or_default();
            let trimmed = text.trim_start();
            let leading = text.len() - trimmed.len();
            match crate::crtprintf::parse_c_double(trimmed.as_bytes()) {
                Some((value, used)) => {
                    write_endptr(win32, arg(args, 1), source, leading + used);
                    win32.set_float_return(crate::api::FloatReturn::F32(value as f32));
                }
                None => write_endptr(win32, arg(args, 1), source, 0),
            }
            0
        }
        "strtol" => {
            let source = arg(args, 0);
            let text = read_ansi(win32, source).unwrap_or_default();
            let (value, consumed) = parse_integer(&text, arg(args, 2) as u32, true);
            write_endptr(win32, arg(args, 1), source, consumed);
            u64::from(value as i32 as u32)
        }
        "strtoul" => {
            let source = arg(args, 0);
            let text = read_ansi(win32, source).unwrap_or_default();
            let (value, consumed) = parse_integer(&text, arg(args, 2) as u32, false);
            write_endptr(win32, arg(args, 1), source, consumed);
            value as u64
        }
        "strtoll" => {
            let source = arg(args, 0);
            let text = read_ansi(win32, source).unwrap_or_default();
            let (value, consumed) = parse_integer(&text, arg(args, 2) as u32, true);
            write_endptr(win32, arg(args, 1), source, consumed);
            value as u64
        }
        "strtoull" => {
            let source = arg(args, 0);
            let text = read_ansi(win32, source).unwrap_or_default();
            let (value, consumed) = parse_integer(&text, arg(args, 2) as u32, false);
            write_endptr(win32, arg(args, 1), source, consumed);
            value as u64
        }
        "strtoui64" => {
            let source = arg(args, 0);
            let text = read_ansi(win32, source).unwrap_or_default();
            let (value, consumed) = parse_integer(&text, arg(args, 2) as u32, false);
            write_endptr(win32, arg(args, 1), source, consumed);
            value as u64
        }
        "strerror" => {
            let message = match arg(args, 0) as u32 {
                0 => "No error",
                2 => "No such file or directory",
                13 => "Permission denied",
                17 => "File exists",
                22 => "Invalid argument",
                28 => "No space left on device",
                _ => "Unknown error",
            };
            let mut bytes = message.as_bytes().to_vec();
            bytes.push(0);
            if win32.k32.strerror_buffer == 0 {
                win32.k32.strerror_buffer = alloc_bytes(win32, &[0u8; 64]);
            }
            let buffer = win32.k32.strerror_buffer;
            if buffer != 0 {
                let _ = win32.memory.write(buffer, &bytes);
            }
            buffer
        }
        "wcslen" => u64::try_from(wide_units(win32, arg(args, 0), 1 << 20).len()).unwrap_or(0),
        "wcscmp" => {
            let a = wide_units(win32, arg(args, 0), 1 << 20);
            let b = wide_units(win32, arg(args, 1), 1 << 20);
            match wide_compare(&a, &b, false, usize::MAX) {
                std::cmp::Ordering::Less => u64::from(u32::MAX),
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        }
        "wcsncmp" => {
            let limit = arg(args, 2) as usize;
            let a = wide_units(win32, arg(args, 0), limit.max(1));
            let b = wide_units(win32, arg(args, 1), limit.max(1));
            match wide_compare(&a, &b, false, limit) {
                std::cmp::Ordering::Less => u64::from(u32::MAX),
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        }
        "wcsicmp" | "wcscoll" => {
            let a = wide_units(win32, arg(args, 0), 1 << 20);
            let b = wide_units(win32, arg(args, 1), 1 << 20);
            match wide_compare(&a, &b, true, usize::MAX) {
                std::cmp::Ordering::Less => u64::from(u32::MAX),
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        }
        "wcsnicmp" => {
            let limit = arg(args, 2) as usize;
            let a = wide_units(win32, arg(args, 0), limit.max(1));
            let b = wide_units(win32, arg(args, 1), limit.max(1));
            match wide_compare(&a, &b, true, limit) {
                std::cmp::Ordering::Less => u64::from(u32::MAX),
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        }
        "btowc" => {
            let c = arg(args, 0) as i32;
            if c == -1 || !(0..128).contains(&c) {
                u64::MAX // WEOF
            } else {
                u64::from(c as u32)
            }
        }
        "wcscpy" => {
            let mut units = wide_units(win32, arg(args, 1), 1 << 20);
            units.push(0);
            let dest = arg(args, 0);
            if write_wide(win32, dest, &units) { dest } else { 0 }
        }
        "wcsdup" => {
            let mut units = wide_units(win32, arg(args, 0), 1 << 20);
            units.push(0);
            let mut bytes = Vec::with_capacity(units.len() * 2);
            for unit in &units {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            alloc_bytes(win32, &bytes)
        }
        "wcsrev" => {
            let dest = arg(args, 0);
            let mut units = wide_units(win32, dest, 1 << 20);
            units.reverse();
            units.push(0);
            if write_wide(win32, dest, &units) { dest } else { 0 }
        }
        "wcscpy_s" => {
            let dest = arg(args, 0);
            let capacity = arg(args, 1) as usize;
            if dest == 0 || capacity == 0 {
                return Some(22); // EINVAL
            }
            let mut units = wide_units(win32, arg(args, 2), 1 << 20);
            if units.len() + 1 > capacity {
                let _ = win32.memory.write_u16(dest, 0);
                return Some(34); // ERANGE
            }
            units.push(0);
            if write_wide(win32, dest, &units) { 0 } else { 22 }
        }
        "wcsncpy" => {
            let dest = arg(args, 0);
            let count = arg(args, 2) as usize;
            let mut units = wide_units(win32, arg(args, 1), 1 << 20);
            units.truncate(count);
            units.resize(count, 0);
            units.push(0);
            if write_wide(win32, dest, &units) { dest } else { 0 }
        }
        "wcsnlen" => {
            let len = wide_units(win32, arg(args, 0), 1 << 20).len() as u64;
            len.min(arg(args, 1))
        }
        "wcspbrk" => {
            let haystack = wide_units(win32, arg(args, 0), 1 << 20);
            let accept = wide_units(win32, arg(args, 1), 1 << 20);
            haystack
                .iter()
                .position(|unit| accept.contains(unit))
                .map_or(0, |index| arg(args, 0) + index as u64 * 2)
        }
        "strncnt" | "_strncnt" => {
            let len = read_ansi(win32, arg(args, 0)).unwrap_or_default().len() as u64;
            len.min(arg(args, 1))
        }
        "clean_type_info_names_internal" | "__clean_type_info_names_internal" => {
            let source = arg(args, 0);
            let buffer = arg(args, 1);
            let capacity = arg(args, 2) as usize;
            if buffer == 0 || capacity == 0 {
                return Some(source);
            }
            let text = read_ansi(win32, source).unwrap_or_default();
            let take = text.len().min(capacity - 1);
            let _ = win32.memory.write(buffer, &text.as_bytes()[..take]);
            let _ = win32.memory.write_u8(buffer + take as u64, 0);
            buffer
        }
        "undname" | "__undname" => {
            // Naive undecoration: `?foo@@YAXH@Z` -> `foo`. The full
            // demangler is not modelled; acceptable for diagnostics.
            let dest = arg(args, 0);
            let mangled = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            let trimmed = mangled.trim_start_matches('?');
            let name: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if dest != 0 {
                let out_size = arg(args, 2) as usize;
                let mut bytes = name.as_bytes().to_vec();
                if out_size > 0 {
                    bytes.truncate(out_size.saturating_sub(1));
                }
                bytes.push(0);
                let _ = win32.memory.write(dest, &bytes);
            }
            dest
        }
        "wcscat" => {
            let dest = arg(args, 0);
            let existing = wide_units(win32, dest, 1 << 20);
            let mut add = wide_units(win32, arg(args, 1), 1 << 20);
            let at = dest + existing.len() as u64 * 2;
            add.push(0);
            if write_wide(win32, at, &add) { dest } else { 0 }
        }
        "wcscat_s" => {
            let dest = arg(args, 0);
            let capacity = arg(args, 1) as usize;
            if dest == 0 || capacity == 0 {
                return Some(22); // EINVAL
            }
            let current = wide_units(win32, dest, 1 << 20);
            let add = wide_units(win32, arg(args, 2), 1 << 20);
            if current.len() + add.len() + 1 > capacity {
                let _ = win32.memory.write_u16(dest, 0);
                return Some(34); // ERANGE
            }
            let mut units = current;
            units.extend(add);
            units.push(0);
            if write_wide(win32, dest, &units) { 0 } else { 22 }
        }
        "wcsncat_s" => {
            let dest = arg(args, 0);
            let capacity = arg(args, 1) as usize;
            if dest == 0 || capacity == 0 {
                return Some(22);
            }
            let current = wide_units(win32, dest, 1 << 20);
            let mut add = wide_units(win32, arg(args, 2), 1 << 20);
            add.truncate(arg(args, 3) as usize);
            if current.len() + add.len() + 1 > capacity {
                let _ = win32.memory.write_u16(dest, 0);
                return Some(34);
            }
            let mut units = current;
            units.extend(add);
            units.push(0);
            if write_wide(win32, dest, &units) { 0 } else { 22 }
        }
        "wcsncpy_s" => {
            let dest = arg(args, 0);
            let capacity = arg(args, 1) as usize;
            if dest == 0 || capacity == 0 {
                return Some(22);
            }
            let mut units = wide_units(win32, arg(args, 2), 1 << 20);
            units.truncate(arg(args, 3) as usize);
            if units.len() + 1 > capacity {
                let _ = win32.memory.write_u16(dest, 0);
                return Some(34);
            }
            units.push(0);
            if write_wide(win32, dest, &units) { 0 } else { 22 }
        }
        "wcsstr" => {
            let haystack = wide_units(win32, arg(args, 0), 1 << 20);
            let needle = wide_units(win32, arg(args, 1), 1 << 20);
            if needle.is_empty() {
                arg(args, 0)
            } else {
                haystack
                    .windows(needle.len())
                    .position(|window| window == needle.as_slice())
                    .map_or(0, |index| arg(args, 0) + index as u64 * 2)
            }
        }
        "wcschr" | "wcsrchr" => {
            let units = wide_units(win32, arg(args, 0), 1 << 20);
            let wanted = arg(args, 1) as u16;
            let found = if key == "wcschr" {
                units.iter().position(|&unit| unit == wanted)
            } else {
                units.iter().rposition(|&unit| unit == wanted)
            };
            found.map_or(0, |index| arg(args, 0) + index as u64 * 2)
        }
        "stricmp" | "strcmpi" => {
            let a = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let b = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            match ansi_compare(&a, &b, true, usize::MAX) {
                std::cmp::Ordering::Less => u64::from(u32::MAX),
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        }
        "strnicmp" | "strncmpi" => {
            let limit = arg(args, 2) as usize;
            let a = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let b = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            match ansi_compare(&a, &b, true, limit) {
                std::cmp::Ordering::Less => u64::from(u32::MAX),
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        }
        "strcspn" => {
            let text = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let reject = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            text.find(|ch| reject.contains(ch)).map_or(text.len(), |index| index) as u64
        }
        "strspn" => {
            let text = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let accept = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            text.find(|ch| !accept.contains(ch)).map_or(text.len(), |index| index) as u64
        }
        "strpbrk" => {
            let source = arg(args, 0);
            let text = read_ansi(win32, source).unwrap_or_default();
            let accept = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            text.find(|ch| accept.contains(ch))
                .map_or(0, |index| source + index as u64)
        }
        "strcoll" => {
            let a = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let b = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            match a.cmp(&b) {
                std::cmp::Ordering::Less => u64::from(u32::MAX),
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        }
        "strxfrm" => {
            let source = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            let dest = arg(args, 0);
            let capacity = arg(args, 2);
            let length = source.len();
            if dest != 0 && capacity as usize > length {
                let mut bytes = source.into_bytes();
                bytes.push(0);
                let _ = win32.memory.write(dest, &bytes);
            }
            length as u64
        }
        "wcsxfrm" => {
            let source = wide_units(win32, arg(args, 1), 1 << 20);
            let dest = arg(args, 0);
            let capacity = arg(args, 2);
            if dest != 0 && capacity as usize > source.len() {
                let mut units = source.clone();
                units.push(0);
                let _ = write_wide(win32, dest, &units);
            }
            source.len() as u64
        }
        "mbstowcs" => {
            let source = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            let limit = arg(args, 2);
            let units: Vec<u16> = source.encode_utf16().collect();
            let count = if limit == 0 || limit as usize > units.len() {
                units.len()
            } else {
                limit as usize
            };
            let dest = arg(args, 0);
            if dest != 0 {
                let _ = write_wide(win32, dest, &units[..count]);
            }
            count as u64
        }
        "wcstombs" => {
            let units = wide_units(win32, arg(args, 1), 1 << 20);
            let text = String::from_utf16_lossy(&units);
            let bytes = text.as_bytes().to_vec();
            let limit = arg(args, 2);
            let count = if limit == 0 || limit as usize > bytes.len() {
                bytes.len()
            } else {
                limit as usize
            };
            let dest = arg(args, 0);
            if dest != 0 {
                let _ = win32.memory.write(dest, &bytes[..count]);
            }
            count as u64
        }
        "rand" => {
            win32.k32.rand_state = win32
                .k32
                .rand_state
                .wrapping_mul(214_013)
                .wrapping_add(2_531_011);
            u64::from((win32.k32.rand_state >> 16) & 0x7FFF)
        }
        "srand" => {
            win32.k32.rand_state = arg(args, 0) as u32;
            0
        }
        "rand_s" => {
            let pointer = arg(args, 0);
            let mut state = win32.k32.rand_s_state | 1;
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            win32.k32.rand_s_state = state;
            if pointer != 0 {
                let _ = win32.memory.write_u32(pointer, state);
            }
            0
        }
        "time64" | "time" => {
            let now = now_unix();
            let pointer = arg(args, 0);
            if pointer != 0 {
                if key == "time" {
                    let _ = win32.memory.write_u32(pointer, now as u32);
                } else {
                    let _ = win32.memory.write_u64(pointer, now as u64);
                }
            }
            now as u64
        }
        "gmtime64" | "localtime64" => {
            let seconds = win32
                .memory
                .read_u64(arg(args, 0))
                .unwrap_or(0) as i64;
            let buffer = time_buffer(win32);
            let fields = unix_to_tm(seconds);
            if write_tm(win32, buffer, fields) { buffer } else { 0 }
        }
        "gmtime64_s" | "localtime64_s" => {
            let out = arg(args, 0);
            let seconds = win32
                .memory
                .read_u64(arg(args, 1))
                .unwrap_or(u64::MAX) as i64;
            let fields = unix_to_tm(seconds);
            if out == 0 || arg(args, 1) == 0 {
                22 // EINVAL
            } else if write_tm(win32, out, fields) {
                0
            } else {
                22
            }
        }
        "gmtime32" | "localtime32" => {
            let seconds = i64::from(win32.memory.read_u32(arg(args, 0)).unwrap_or(0) as i32);
            let buffer = time_buffer(win32);
            let fields = unix_to_tm(seconds);
            if write_tm(win32, buffer, fields) { buffer } else { 0 }
        }
        "gmtime32_s" | "localtime32_s" => {
            let out = arg(args, 0);
            if out == 0 || arg(args, 1) == 0 {
                22 // EINVAL
            } else {
                let seconds =
                    i64::from(win32.memory.read_u32(arg(args, 1)).unwrap_or(0) as i32);
                if write_tm(win32, out, unix_to_tm(seconds)) { 0 } else { 22 }
            }
        }
        "time32" => {
            let now = now_unix();
            let pointer = arg(args, 0);
            if pointer != 0 {
                let _ = win32.memory.write_u32(pointer, now as u32);
            }
            u64::from(now as u32)
        }
        "mktime64" | "mktime" | "mktime32" => {
            let value = tm_to_unix(&read_tm(win32, arg(args, 0)));
            if key == "mktime32" {
                (value as i32 as i64) as u64
            } else {
                value as u64
            }
        }
        "clock" => {
            let elapsed = win32.k32.clock_start.elapsed();
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        }
        "lseeki64" | "lseek" => {
            // The first argument is a CRT descriptor; resolve it to the
            // sandbox handle (falling back to a raw handle for callers that
            // pass one directly).
            let handle = win32.crt_fd_handle(arg(args, 0)).unwrap_or_else(|| arg(args, 0));
            // On x86 a 64-bit argument occupies two 32-bit stack slots.
            let (offset, origin_index) = if key == "lseeki64" && win32.arch() == GuestArch::X86 {
                (
                    ((arg(args, 2) << 32) | (arg(args, 1) & 0xffff_ffff)) as i64,
                    3,
                )
            } else {
                (arg(args, 1) as i64, 2)
            };
            let origin = arg(args, origin_index) as u32;
            match win32.files.seek(handle, offset, origin) {
                Ok(position) => position,
                Err(_) => u64::MAX,
            }
        }
        "commit" => {
            let handle = win32.crt_fd_handle(arg(args, 0)).unwrap_or_else(|| arg(args, 0));
            if win32.files.flush(handle).is_ok() { 0 } else { u64::MAX }
        }
        "access" => {
            let path = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            match win32.files.policy().resolve(&path) {
                Ok(resolved) => {
                    let mode = arg(args, 1) as u32;
                    let exists = resolved.host_path.exists();
                    let writable = mode & 2 == 0 || resolved.writable;
                    u64::from(exists && writable)
                }
                Err(_) => 0,
            }
        }
        "unlink" => {
            let path = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            match win32.files.delete_file(&path) {
                Ok(()) => 0,
                Err(error) => {
                    set_errno(win32, error.win32_code());
                    u64::MAX
                }
            }
        }
        "wunlink" => {
            let path = String::from_utf16_lossy(&wide_units(win32, arg(args, 0), 4096));
            match win32.files.delete_file(&path) {
                Ok(()) => 0,
                Err(error) => {
                    set_errno(win32, error.win32_code());
                    u64::MAX
                }
            }
        }
        "remove" | "wremove" => {
            let path = if key == "remove" {
                read_ansi(win32, arg(args, 0)).unwrap_or_default()
            } else {
                String::from_utf16_lossy(&wide_units(win32, arg(args, 0), 4096))
            };
            if win32.files.delete_file(&path).is_ok() || win32.files.remove_directory(&path).is_ok() {
                0
            } else {
                set_errno(win32, 2);
                u64::MAX
            }
        }
        "mkdir" | "wmkdir" => {
            let path = if key == "mkdir" {
                read_ansi(win32, arg(args, 0)).unwrap_or_default()
            } else {
                String::from_utf16_lossy(&wide_units(win32, arg(args, 0), 4096))
            };
            match win32.files.create_directory(&path) {
                Ok(()) => 0,
                Err(error) => {
                    set_errno(win32, error.win32_code());
                    u64::MAX
                }
            }
        }
        "rmdir" => {
            let path = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            match win32.files.remove_directory(&path) {
                Ok(()) => 0,
                Err(error) => {
                    set_errno(win32, error.win32_code());
                    u64::MAX
                }
            }
        }
        "rename" | "wrename" => {
            let (from, to) = if key == "rename" {
                (
                    read_ansi(win32, arg(args, 0)).unwrap_or_default(),
                    read_ansi(win32, arg(args, 1)).unwrap_or_default(),
                )
            } else {
                (
                    String::from_utf16_lossy(&wide_units(win32, arg(args, 0), 4096)),
                    String::from_utf16_lossy(&wide_units(win32, arg(args, 1), 4096)),
                )
            };
            let host_from = win32.files.policy().resolve(&from).map(|r| r.host_path);
            let host_to = win32.files.policy().resolve(&to).map(|r| r.host_path);
            match (host_from, host_to) {
                (Ok(host_from), Ok(host_to)) if std::fs::rename(&host_from, &host_to).is_ok() => 0,
                _ => {
                    set_errno(win32, 2);
                    u64::MAX
                }
            }
        }
        "getcwd" => {
            let buffer = arg(args, 0);
            let size = arg(args, 1);
            let directory = win32.current_directory().to_owned();
            if buffer == 0 {
                let mut bytes = directory.as_bytes().to_vec();
                bytes.push(0);
                alloc_bytes(win32, &bytes)
            } else if size as usize > directory.len() {
                let _ = win32.memory.write(buffer, directory.as_bytes());
                let _ = win32.memory.write_u8(buffer + directory.len() as u64, 0);
                buffer
            } else {
                set_errno(win32, 34); // ERANGE
                0
            }
        }
        "strnlen" => {
            let len = read_ansi(win32, arg(args, 0)).map_or(0, |s| s.len() as u64);
            len.min(arg(args, 1))
        }
        "filelengthi64" => {
            let Some(handle) = win32.crt_fd_handle(arg(args, 0)) else {
                set_errno(win32, 9);
                return Some(u64::MAX);
            };
            match win32.files.handle_info(handle) {
                Some((_, info)) => info.size,
                None => {
                    set_errno(win32, 9);
                    u64::MAX
                }
            }
        }
        "wcstoul" => {
            let source = arg(args, 0);
            let text = String::from_utf16_lossy(&wide_units(win32, source, 1 << 20));
            let trimmed = text.trim_start();
            let leading = text.chars().count() - trimmed.chars().count();
            let (value, consumed) = parse_integer(trimmed, arg(args, 2) as u32, false);
            let used_units = leading + trimmed[..consumed.min(trimmed.len())].chars().count();
            write_endptr(win32, arg(args, 1), source, used_units * 2);
            u64::from(value as u32)
        }
        "wsopen_s" | "_wsopen_s" => dispatch(win32, "wsopen", args).unwrap_or(u64::MAX),
        "chdir" => {
            let path = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            match win32.files.policy().resolve(&path) {
                Ok(resolved) if resolved.host_path.is_dir() => {
                    let guest =
                        crate::path::resolve_absolute(&path, win32.current_directory());
                    if win32.set_current_directory_str(&guest) {
                        0
                    } else {
                        set_errno(win32, 2);
                        u64::MAX
                    }
                }
                _ => {
                    set_errno(win32, 2);
                    u64::MAX
                }
            }
        }
        "wchdir" | "_wchdir" => match wide_arg_to_ansi(win32, arg(args, 0)) {
            Some(ansi) => dispatch(win32, "chdir", &[ansi]).unwrap_or(u64::MAX),
            None => u64::MAX,
        },
        "wchmod" | "_wchmod" => match wide_arg_to_ansi(win32, arg(args, 0)) {
            Some(ansi) => dispatch(win32, "chmod", &[ansi, arg(args, 1)]).unwrap_or(u64::MAX),
            None => u64::MAX,
        },
        "wrmdir" | "_wrmdir" => match wide_arg_to_ansi(win32, arg(args, 0)) {
            Some(ansi) => dispatch(win32, "rmdir", &[ansi]).unwrap_or(u64::MAX),
            None => u64::MAX,
        },
        "wgetcwd" | "_wgetcwd" => {
            let buffer = arg(args, 0);
            let size = arg(args, 1);
            let directory = win32.current_directory().to_owned();
            let needed = directory.encode_utf16().count() as u64 + 1;
            if buffer == 0 {
                let mut bytes = Vec::new();
                for unit in directory.encode_utf16().chain(std::iter::once(0)) {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                alloc_bytes(win32, &bytes)
            } else if size >= needed {
                let mut units: Vec<u16> = directory.encode_utf16().collect();
                units.push(0);
                if write_wide(win32, buffer, &units) { buffer } else { 0 }
            } else {
                set_errno(win32, 34); // ERANGE
                0
            }
        }
        "findfirst" | "findfirst64" | "findfirst64i32" | "findfirst32i64" => {
            let layout = match key {
                "findfirst64" => 1,
                "findfirst64i32" => 2,
                _ => 0,
            };
            let pattern = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let mut queue = crt_collect_find_entries(win32, &pattern);
            match queue.pop_front() {
                None => {
                    set_errno(win32, 2); // ENOENT
                    u64::MAX
                }
                Some(first) => {
                    let handle = win32.handles.insert(crate::handle::KernelObject::File {
                        name: format!("crtfind:{pattern}"),
                    });
                    win32.find_handles.insert(handle, queue);
                    if crt_write_find_data(win32, arg(args, 1), &first, layout) {
                        handle
                    } else {
                        set_errno(win32, 22);
                        u64::MAX
                    }
                }
            }
        }
        "findnext" | "findnext64" | "findnext64i32" | "findnext32i64" => {
            let layout = match key {
                "findnext64" => 1,
                "findnext64i32" => 2,
                _ => 0,
            };
            let handle = arg(args, 0);
            let entry = win32
                .find_handles
                .get_mut(&handle)
                .and_then(std::collections::VecDeque::pop_front);
            match entry {
                Some(entry) => {
                    if crt_write_find_data(win32, arg(args, 1), &entry, layout) {
                        0
                    } else {
                        set_errno(win32, 22);
                        u64::MAX
                    }
                }
                None => {
                    set_errno(win32, 2);
                    u64::MAX
                }
            }
        }
        "findclose" => {
            if win32.find_handles.remove(&arg(args, 0)).is_some() {
                0
            } else {
                set_errno(win32, 9);
                u64::MAX
            }
        }
        "chsize" | "chsize_s" => {
            let Some(handle) = win32.crt_fd_handle(arg(args, 0)) else {
                set_errno(win32, 9);
                return Some(u64::MAX);
            };
            let size = if key == "chsize_s" && win32.arch() == GuestArch::X86 {
                (arg(args, 2) << 32) | (arg(args, 1) & 0xffff_ffff)
            } else {
                arg(args, 1)
            };
            let truncated = win32
                .files
                .handle_info(handle)
                .and_then(|(path, _)| win32.files.policy().resolve(&path).ok())
                .and_then(|resolved| {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&resolved.host_path)
                        .ok()
                        .and_then(|file| file.set_len(size).ok().map(|()| ()))
                });
            match truncated {
                Some(()) => 0,
                None => {
                    set_errno(win32, 9);
                    u64::MAX
                }
            }
        }
        "utime" | "utime64" | "_utime64" => {
            let path = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let params = crate::files::OpenParams {
                path: path.clone(),
                read: true,
                write: true,
                append: false,
                delete_access: false,
                share_read: true,
                share_write: true,
                share_delete: false,
                disposition: 3, // OPEN_EXISTING
                attributes: 0x80,
                flags: 0,
            };
            match win32.files.open(&params, &mut win32.handles) {
                Ok(handle) => {
                    let times_ptr = arg(args, 1);
                    let read_secs = |win32: &Win32, at: u64| -> Option<std::time::SystemTime> {
                        if at == 0 {
                            return None;
                        }
                        let secs = win32.memory.read_u64(at).ok()? as i64;
                        if secs <= 0 {
                            None
                        } else {
                            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64))
                        }
                    };
                    let ptr_size = if win32.arch() == GuestArch::X64 { 8u64 } else { 4 };
                    let (accessed, modified) = if times_ptr == 0 {
                        (None, None)
                    } else {
                        (
                            read_secs(win32, times_ptr),
                            read_secs(win32, times_ptr + ptr_size),
                        )
                    };
                    let result = win32.files.set_times(handle, accessed, modified);
                    let _ = win32.files.close(handle, &mut win32.handles);
                    match result {
                        Ok(()) => 0,
                        Err(_) => {
                            set_errno(win32, 13);
                            u64::MAX
                        }
                    }
                }
                Err(e) => {
                    set_errno(win32, e.win32_code());
                    u64::MAX
                }
            }
        }
        "fullpath" | "_fullpath" => {
            let buffer = arg(args, 0);
            let path = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            let maxlen = arg(args, 2) as usize;
            let full = crate::path::resolve_absolute(&path, win32.current_directory());
            if buffer == 0 {
                let mut bytes = full.as_bytes().to_vec();
                bytes.push(0);
                alloc_bytes(win32, &bytes)
            } else if maxlen <= full.len() {
                set_errno(win32, 34);
                0
            } else {
                let _ = win32.memory.write(buffer, full.as_bytes());
                let _ = win32.memory.write_u8(buffer + full.len() as u64, 0);
                buffer
            }
        }
        "wfullpath" | "_wfullpath" => {
            let buffer = arg(args, 0);
            let maxlen = arg(args, 2);
            let path = String::from_utf16_lossy(&wide_units(win32, arg(args, 1), 1 << 20));
            let full = crate::path::resolve_absolute(&path, win32.current_directory());
            let units: Vec<u16> = full.encode_utf16().chain(std::iter::once(0)).collect();
            if buffer == 0 {
                let mut bytes = Vec::with_capacity(units.len() * 2);
                for unit in &units {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                alloc_bytes(win32, &bytes)
            } else if maxlen < units.len() as u64 {
                set_errno(win32, 34);
                0
            } else if write_wide(win32, buffer, &units) {
                buffer
            } else {
                0
            }
        }
        "makepath_s" | "_makepath_s" => {
            let buffer = arg(args, 0);
            let size = arg(args, 1) as usize;
            if buffer == 0 || size == 0 {
                return Some(22); // EINVAL
            }
            let read = |index: usize| -> String {
                if arg(args, index) == 0 {
                    String::new()
                } else {
                    read_ansi(win32, arg(args, index)).unwrap_or_default()
                }
            };
            let mut ext = read(5);
            if !ext.is_empty() && !ext.starts_with('.') {
                ext = format!(".{ext}");
            }
            let text = format!("{}{}{}{ext}", read(2), read(3), read(4));
            if text.len() + 1 > size {
                let _ = win32.memory.write_u8(buffer, 0);
                return Some(34); // ERANGE
            }
            let _ = win32.memory.write(buffer, text.as_bytes());
            let _ = win32.memory.write_u8(buffer + text.len() as u64, 0);
            0
        }
        "wmakepath_s" | "_wmakepath_s" => {
            let buffer = arg(args, 0);
            let size = arg(args, 1) as usize;
            if buffer == 0 || size == 0 {
                return Some(22);
            }
            let read = |index: usize| -> String {
                if arg(args, index) == 0 {
                    String::new()
                } else {
                    String::from_utf16_lossy(&wide_units(win32, arg(args, index), 1 << 20))
                }
            };
            let mut ext = read(5);
            if !ext.is_empty() && !ext.starts_with('.') {
                ext = format!(".{ext}");
            }
            let text = format!("{}{}{}{ext}", read(2), read(3), read(4));
            let units: Vec<u16> = text.encode_utf16().collect();
            if units.len() + 1 > size {
                let _ = win32.memory.write_u16(buffer, 0);
                return Some(34);
            }
            let mut with_null = units.clone();
            with_null.push(0);
            if write_wide(win32, buffer, &with_null) { 0 } else { 22 }
        }
        "splitpath_s" | "_splitpath_s" => {
            let path = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let (drive, dir, name, ext) = split_path(&path);
            let mut result = 0u64;
            for (buf_index, size_index, part) in [
                (1usize, 2usize, &drive),
                (3, 4, &dir),
                (5, 6, &name),
                (7, 8, &ext),
            ] {
                let buffer = arg(args, buf_index);
                let size = arg(args, size_index) as usize;
                if buffer == 0 || size == 0 {
                    result = 22;
                    continue;
                }
                if part.len() + 1 > size {
                    let _ = win32.memory.write_u8(buffer, 0);
                    result = 34;
                    continue;
                }
                let _ = win32.memory.write(buffer, part.as_bytes());
                let _ = win32.memory.write_u8(buffer + part.len() as u64, 0);
            }
            result
        }
        "wsplitpath_s" | "_wsplitpath_s" => {
            let path = String::from_utf16_lossy(&wide_units(win32, arg(args, 0), 1 << 20));
            let (drive, dir, name, ext) = split_path(&path);
            let mut result = 0u64;
            for (buf_index, size_index, part) in [
                (1usize, 2usize, &drive),
                (3, 4, &dir),
                (5, 6, &name),
                (7, 8, &ext),
            ] {
                let buffer = arg(args, buf_index);
                let size = arg(args, size_index) as usize;
                if buffer == 0 || size == 0 {
                    result = 22;
                    continue;
                }
                let units: Vec<u16> = part.encode_utf16().collect();
                if units.len() + 1 > size {
                    let _ = win32.memory.write_u16(buffer, 0);
                    result = 34;
                    continue;
                }
                let mut with_null = units.clone();
                with_null.push(0);
                let _ = write_wide(win32, buffer, &with_null);
            }
            result
        }
        "wtoi" => {
            let text = String::from_utf16_lossy(&wide_units(win32, arg(args, 0), 1 << 20));
            u64::from(parse_integer(&text, 10, true).0 as i32 as u32)
        }
        "memicmp" => {
            // Chunked compare: the guest count is uncapped input to
            // two host allocations in the old version.
            let count = arg(args, 2);
            let mut result = 0i64;
            let mut offset = 0u64;
            while offset < count && result == 0 {
                let n = (count - offset).min(8192) as usize;
                let mut a = vec![0u8; n];
                let mut b = vec![0u8; n];
                let _ = win32.memory.read(arg(args, 0) + offset, &mut a);
                let _ = win32.memory.read(arg(args, 1) + offset, &mut b);
                for (x, y) in a.iter().zip(b.iter()) {
                    let (x, y) = (x.to_ascii_lowercase(), y.to_ascii_lowercase());
                    if x != y {
                        result = i64::from(i32::from(x) - i32::from(y));
                        break;
                    }
                }
                offset += n as u64;
            }
            result as u64
        }
        "mbscmp" => {
            let a = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let b = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            match a.as_bytes().cmp(b.as_bytes()) {
                std::cmp::Ordering::Less => (-1i32) as i64 as u64,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }
        }
        "pipe" | "_pipe" => {
            // CRT fd pipes are not modelled (Win32 `CreatePipe` exists);
            // fail honestly.
            set_errno(win32, 38); // ENOSYS in the MSVC CRT numbering
            u64::MAX
        }
        "chmod" => {
            let path = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let mode = arg(args, 1) as u32;
            let attributes = if mode & 0o200 == 0 { 0x01 } else { 0x80 };
            match win32.files.set_attributes(&path, attributes) {
                Ok(()) => 0,
                Err(_) => u64::MAX,
            }
        }
        "itoa" | "ltoa" => {
            let radix = arg(args, 2) as u32;
            if !(2..=36).contains(&radix) {
                return Some(0);
            }
            // `int`/`long` are 32-bit on Windows: sign-extend the slot.
            let value = arg(args, 0) as u32 as i32;
            let (magnitude, negative) = if radix == 10 {
                (u64::from(value.unsigned_abs()), value < 0)
            } else {
                // Non-decimal conversions use the unsigned bit pattern.
                (u64::from(value as u32), false)
            };
            let text = format_integer(magnitude, radix, negative);
            let buffer = arg(args, 1);
            if buffer == 0 {
                return Some(0);
            }
            let _ = win32.memory.write(buffer, text.as_bytes());
            let _ = win32.memory.write_u8(buffer + text.len() as u64, 0);
            buffer
        }
        "i64toa" | "ui64toa" => {
            // On x86 the 64-bit value occupies two 32-bit stack slots.
            let x86 = win32.arch() == GuestArch::X86;
            let raw = if x86 {
                (arg(args, 0) & 0xffff_ffff) | (arg(args, 1) << 32)
            } else {
                arg(args, 0)
            };
            let buffer = arg(args, if x86 { 2 } else { 1 });
            let radix = arg(args, if x86 { 3 } else { 2 }) as u32;
            if !(2..=36).contains(&radix) {
                return Some(0);
            }
            let (magnitude, negative) = if key == "i64toa" {
                let value = raw as i64;
                if radix == 10 {
                    (value.unsigned_abs(), value < 0)
                } else {
                    (raw, false)
                }
            } else {
                (raw, false)
            };
            let text = format_integer(magnitude, radix, negative);
            if buffer == 0 {
                return Some(0);
            }
            let _ = win32.memory.write(buffer, text.as_bytes());
            let _ = win32.memory.write_u8(buffer + text.len() as u64, 0);
            buffer
        }
        "ultoa" => {
            let radix = arg(args, 2) as u32;
            if !(2..=36).contains(&radix) {
                return Some(0);
            }
            let value = u64::from(arg(args, 0) as u32);
            let text = format_integer(value, radix, false);
            let buffer = arg(args, 1);
            if buffer == 0 {
                return Some(0);
            }
            let _ = win32.memory.write(buffer, text.as_bytes());
            let _ = win32.memory.write_u8(buffer + text.len() as u64, 0);
            buffer
        }
        "strlwr" | "strupr" | "strrev" => {
            let pointer = arg(args, 0);
            if pointer == 0 {
                return Some(0);
            }
            let text = read_ansi(win32, pointer).unwrap_or_default();
            let bytes = text.as_bytes();
            let out: Vec<u8> = match key {
                "strlwr" => bytes.iter().map(u8::to_ascii_lowercase).collect(),
                "strupr" => bytes.iter().map(u8::to_ascii_uppercase).collect(),
                _ => bytes.iter().rev().copied().collect(),
            };
            let _ = win32.memory.write(pointer, &out);
            pointer
        }
        "strtok" => {
            let delimiters = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            let mut cursor = arg(args, 0);
            if cursor == 0 {
                cursor = win32.crt.strtok_next;
            }
            if cursor == 0 {
                return Some(0);
            }
            let is_delimiter = |byte: u8| delimiters.as_bytes().contains(&byte);
            // Skip leading delimiters.
            loop {
                let byte = win32.memory.read_u8(cursor).unwrap_or(0);
                if byte == 0 {
                    win32.crt.strtok_next = 0;
                    return Some(0);
                }
                if !is_delimiter(byte) {
                    break;
                }
                cursor += 1;
            }
            let token = cursor;
            loop {
                let byte = win32.memory.read_u8(cursor).unwrap_or(0);
                if byte == 0 {
                    win32.crt.strtok_next = 0;
                    return Some(token);
                }
                if is_delimiter(byte) {
                    let _ = win32.memory.write_u8(cursor, 0);
                    win32.crt.strtok_next = cursor + 1;
                    return Some(token);
                }
                cursor += 1;
            }
        }
        "assert" => {
            // UCRT `_assert(expression, file, line)`: report and abort.
            let expression = read_ansi(win32, arg(args, 0)).unwrap_or_default();
            let file = read_ansi(win32, arg(args, 1)).unwrap_or_default();
            let line = arg(args, 2);
            let message = format!("Assertion failed: {expression}, file {file}, line {line}\n");
            let stream = win32.crt_std_stream(2);
            let _ = win32.crt_stream_write(stream, message.as_bytes());
            win32.begin_clean_shutdown(3);
            0
        }
        _ => return None,
    };
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::{GuestArch, Protect};

    const SCRATCH: u64 = 0x0030_0000;

    fn setup(arch: GuestArch) -> Win32 {
        let mut win32 = Win32::new();
        win32.set_arch(arch);
        win32.memory.reserve(SCRATCH, 0x1_0000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
            .unwrap();
        win32
    }

    fn put(win32: &mut Win32, address: u64, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        win32.memory.write(address, &bytes).unwrap();
    }

    fn get(win32: &Win32, address: u64) -> String {
        win32.memory.read_cstring(address, 4096).unwrap()
    }

    fn put_wide(win32: &mut Win32, address: u64, text: &str) {
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        write_wide(win32, address, &units);
    }

    #[test]
    fn getenv_and_integer_parsing() {
        let mut win32 = setup(GuestArch::X64);
        win32.env.set("NEX_TEST", "value42");
        let name = SCRATCH;
        put(&mut win32, name, "nex_test");
        let value = win32.dispatch("msvcrt.dll", "getenv", &[name]).unwrap();
        assert_eq!(get(&win32, value), "value42");
        put(&mut win32, name, "NOPE");
        assert_eq!(win32.dispatch("msvcrt.dll", "getenv", &[name]), Some(0));

        let text = SCRATCH + 0x100;
        put(&mut win32, text, "  -1234xyz");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "atoi", &[text]),
            Some(u64::from((-1234i32) as u32))
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "atoi64", &[text]),
            Some((-1234i64) as u64)
        );
        let end = SCRATCH + 0x200;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "strtol", &[text, end, 10]),
            Some(u64::from((-1234i32) as u32))
        );
        assert_eq!(win32.memory.read_u64(end).unwrap(), text + 7);

        put(&mut win32, text, "0x1f");
        assert_eq!(win32.dispatch("msvcrt.dll", "strtoul", &[text, 0, 0]), Some(31));
    }

    #[test]
    fn strtol_endptr_is_pointer_width_aware() {
        let mut win32 = setup(GuestArch::X86);
        let text = SCRATCH;
        put(&mut win32, text, "77!");
        let end = SCRATCH + 0x100;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "strtol", &[text, end, 10]),
            Some(77)
        );
        assert_eq!(win32.memory.read_u32(end).unwrap() as u64, text + 2);
    }

    #[test]
    fn wide_string_helpers() {
        let mut win32 = setup(GuestArch::X64);
        let text = SCRATCH;
        put_wide(&mut win32, text, "hello");
        assert_eq!(win32.dispatch("msvcrt.dll", "wcslen", &[text]), Some(5));
        let copy = SCRATCH + 0x100;
        assert_eq!(win32.dispatch("msvcrt.dll", "wcscpy", &[copy, text]), Some(copy));
        assert_eq!(win32.dispatch("msvcrt.dll", "wcscmp", &[copy, text]), Some(0));
        let tail = SCRATCH + 0x200;
        put_wide(&mut win32, tail, " world");
        win32.dispatch("msvcrt.dll", "wcscat", &[copy, tail]);
        assert_eq!(win32.dispatch("msvcrt.dll", "wcslen", &[copy]), Some(11));
        let needle = SCRATCH + 0x300;
        put_wide(&mut win32, needle, "world");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "wcsstr", &[copy, needle]),
            Some(copy + 6 * 2)
        );
        put_wide(&mut win32, tail, "HELLO world");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "wcsicmp", &[copy, tail]),
            Some(0)
        );
    }

    #[test]
    fn case_insensitive_and_span_functions() {
        let mut win32 = setup(GuestArch::X64);
        let a = SCRATCH;
        let b = SCRATCH + 0x100;
        put(&mut win32, a, "AbCdEf");
        put(&mut win32, b, "abcdef");
        assert_eq!(win32.dispatch("msvcrt.dll", "stricmp", &[a, b]), Some(0));
        assert_eq!(win32.dispatch("msvcrt.dll", "strnicmp", &[a, b, 6]), Some(0));
        assert_ne!(win32.dispatch("msvcrt.dll", "stricmp", &[a, b]), Some(1));

        let set = SCRATCH + 0x200;
        put(&mut win32, set, "cd");
        assert_eq!(win32.dispatch("msvcrt.dll", "strcspn", &[a, set]), Some(3));
        assert_eq!(win32.dispatch("msvcrt.dll", "strspn", &[b, set]), Some(0));
        put(&mut win32, set, "ab");
        assert_eq!(win32.dispatch("msvcrt.dll", "strspn", &[b, set]), Some(2));
        assert_eq!(
            win32.dispatch("msvcrt.dll", "strpbrk", &[a, set]),
            Some(a + 1)
        );
    }

    #[test]
    fn random_is_deterministic() {
        let mut win32 = setup(GuestArch::X64);
        win32.dispatch("msvcrt.dll", "srand", &[1]);
        let first = win32.dispatch("msvcrt.dll", "rand", &[]).unwrap();
        let second = win32.dispatch("msvcrt.dll", "rand", &[]).unwrap();
        assert_ne!(first, second);
        win32.dispatch("msvcrt.dll", "srand", &[1]);
        assert_eq!(win32.dispatch("msvcrt.dll", "rand", &[]), Some(first));
        let out = SCRATCH;
        assert_eq!(win32.dispatch("msvcrt.dll", "rand_s", &[out]), Some(0));
        assert_ne!(win32.memory.read_u32(out).unwrap(), 0);
    }

    #[test]
    fn time_conversion_roundtrip() {
        let mut win32 = setup(GuestArch::X64);
        // 2024-01-02 03:04:05 UTC -> unix seconds.
        let seconds = 1_704_164_645i64;
        let stored = SCRATCH;
        win32.memory.write_u64(stored, seconds as u64).unwrap();
        let tm = win32
            .dispatch("msvcrt.dll", "gmtime64", &[stored])
            .unwrap();
        assert_eq!(win32.memory.read_u32(tm + 12).unwrap(), 2); // tm_mday
        assert_eq!(win32.memory.read_u32(tm + 16).unwrap(), 0); // tm_mon
        assert_eq!(win32.memory.read_u32(tm + 20).unwrap(), 124); // tm_year
        assert_eq!(win32.memory.read_u32(tm + 8).unwrap(), 3); // tm_hour
        assert_eq!(win32.memory.read_u32(tm + 4).unwrap(), 4); // tm_min
        assert_eq!(win32.memory.read_u32(tm).unwrap(), 5); // tm_sec
        assert_eq!(
            win32.dispatch("msvcrt.dll", "mktime64", &[tm]),
            Some(seconds as u64)
        );

        let out = SCRATCH + 0x100;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "gmtime64_s", &[out, stored]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u32(out + 12).unwrap(), 2);
        assert_eq!(
            win32.dispatch("msvcrt.dll", "localtime64_s", &[out, 0]),
            Some(22)
        );

        let now = win32.dispatch("msvcrt.dll", "time64", &[0]).unwrap();
        assert!(now > 1_700_000_000);
    }

    #[test]
    fn filesystem_wrappers_use_the_sandbox() {
        let root = std::env::temp_dir().join(format!("nexarch-crt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root(
            "C:\\",
            root.clone(),
        ));
        let dir = SCRATCH;
        put(&mut win32, dir, "C:\\sub");
        assert_eq!(win32.dispatch("msvcrt.dll", "mkdir", &[dir, 0]), Some(0));
        assert!(root.join("sub").is_dir());

        let file = SCRATCH + 0x100;
        put(&mut win32, file, "C:\\sub\\a.txt");
        std::fs::write(root.join("sub").join("a.txt"), b"x").unwrap();
        assert_eq!(win32.dispatch("msvcrt.dll", "access", &[file, 0]), Some(1));
        let renamed = SCRATCH + 0x200;
        put(&mut win32, renamed, "C:\\sub\\b.txt");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "rename", &[file, renamed]),
            Some(0)
        );
        assert!(root.join("sub").join("b.txt").exists());
        assert_eq!(
            win32.dispatch("msvcrt.dll", "unlink", &[renamed]),
            Some(0)
        );
        assert!(!root.join("sub").join("b.txt").exists());
        assert_eq!(win32.dispatch("msvcrt.dll", "rmdir", &[dir]), Some(0));
        assert!(!root.join("sub").exists());
    }

    #[test]
    fn lseeki64_moves_file_position() {
        let root = std::env::temp_dir().join(format!("nexarch-crt-seek-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("data.bin"), b"0123456789").unwrap();
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root(
            "C:\\",
            root.clone(),
        ));
        let name = SCRATCH;
        put_wide(&mut win32, name, "C:\\data.bin");
        let handle = win32
            .dispatch("kernel32.dll", "CreateFileW", &[name, 0x8000_0000, 3, 0, 3, 0x80, 0])
            .unwrap();
        assert_eq!(
            win32.dispatch("msvcrt.dll", "lseeki64", &[handle, 4, 0]),
            Some(4)
        );
        let mut byte = [0u8; 1];
        win32
            .dispatch("kernel32.dll", "ReadFile", &[handle, SCRATCH + 0x100, 1, SCRATCH + 0x200, 0]);
        win32.memory.read(SCRATCH + 0x100, &mut byte).unwrap();
        assert_eq!(byte, [b'4']);
        assert_eq!(
            win32.dispatch("msvcrt.dll", "lseeki64", &[handle, 0, 2]),
            Some(10)
        );
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;
    use nexarch_common::Protect;

    const SCRATCH: u64 = 0x0030_0000;

    fn setup(arch: GuestArch) -> Win32 {
        let mut win32 = Win32::new();
        win32.set_arch(arch);
        win32.memory.reserve(SCRATCH, 0x1_0000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
            .unwrap();
        win32
    }

    fn put(win32: &mut Win32, address: u64, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        win32.memory.write(address, &bytes).unwrap();
    }

    fn get(win32: &Win32, address: u64) -> String {
        win32.memory.read_cstring(address, 4096).unwrap()
    }

    #[test]
    fn startup_environment_publishes_environ_arrays() {
        let mut win32 = setup(GuestArch::X64);
        win32.env.set("PATH", "C:\\bin");
        win32.env.set("HOME", "C:\\home");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_initialize_narrow_environment", &[]),
            Some(0)
        );
        let array = win32
            .memory
            .read_u64(win32.crt_scratch + 0x328)
            .unwrap();
        assert_ne!(array, 0);
        let first = win32.memory.read_u64(array).unwrap();
        assert_eq!(get(&win32, first), "HOME=C:\\home");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_initialize_wide_environment", &[]),
            Some(0)
        );
        let wide_array = win32
            .memory
            .read_u64(win32.crt_scratch + 0x330)
            .unwrap();
        let first_wide = win32.memory.read_u64(wide_array).unwrap();
        let mut units = Vec::new();
        for index in 0..16 {
            let unit = win32.memory.read_u16(first_wide + index * 2).unwrap();
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        assert_eq!(String::from_utf16(&units).unwrap(), "HOME=C:\\home");
    }

    #[test]
    fn popen_pclose_empty_pipe_stream() {
        let mut win32 = setup(GuestArch::X64);
        let root = sandbox_root("popen");
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root(
            "C:\\",
            root,
        ));
        put_bytes(&mut win32, SCRATCH, b"dir\0");
        put_bytes(&mut win32, SCRATCH + 0x100, b"r\0");
        let stream = win32
            .dispatch("msvcrt.dll", "_popen", &[SCRATCH, SCRATCH + 0x100])
            .unwrap();
        assert_ne!(stream, 0, "popen errno={}", win32.crt_errno());
        // No child ran, so reads hit EOF immediately.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "fread", &[SCRATCH + 0x200, 1, 1, stream]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_pclose", &[stream]),
            Some(u64::MAX)
        );
        assert_eq!(win32.crt_errno(), 10); // ECHILD
        // An unknown mode is EINVAL with a null stream.
        put_bytes(&mut win32, SCRATCH + 0x100, b"x\0");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_popen", &[SCRATCH, SCRATCH + 0x100]),
            Some(0)
        );
        assert_eq!(win32.crt_errno(), 22); // EINVAL
    }

    #[test]
    fn raise_mbstrlen_heapmin_and_wide_console() {
        let mut win32 = setup(GuestArch::X64);
        // raise with a guest handler queues delivery for the session.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "signal", &[2, 0x5000]),
            Some(0)
        );
        assert_eq!(win32.dispatch("msvcrt.dll", "raise", &[2]), Some(0));
        assert_eq!(win32.crt.pending_signals.back(), Some(&2));
        // SIG_IGN (1) delivers silently without queueing.
        assert_eq!(win32.dispatch("msvcrt.dll", "signal", &[8, 1]), Some(0));
        assert_eq!(win32.dispatch("msvcrt.dll", "raise", &[8]), Some(0));
        assert_eq!(win32.crt.pending_signals.len(), 1);
        // Invalid signal numbers fail with EINVAL.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "raise", &[0]),
            Some(u64::MAX)
        );
        assert_eq!(win32.crt_errno(), 22);
        // _mbstrlen counts UTF-8 code points: "aé€" is three characters.
        put_bytes(
            &mut win32,
            SCRATCH,
            &[0x61, 0xc3, 0xa9, 0xe2, 0x82, 0xac, 0x00],
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_mbstrlen", &[SCRATCH]),
            Some(3)
        );
        assert_eq!(win32.dispatch("msvcrt.dll", "_heapmin", &[]), Some(0));
        // _putwch writes UTF-8 to stdout and returns the character.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_putwch", &[0x00e9]),
            Some(0xe9)
        );
        assert!(win32.debug_log().iter().any(|line| line.contains('é')));
        // _getwch at end of input is WEOF.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_getwch", &[]),
            Some(u64::MAX)
        );
    }

    #[test]
    fn locale_signal_and_timezone_state() {
        let mut win32 = setup(GuestArch::X64);
        let requested = SCRATCH;
        put(&mut win32, requested, "C");
        let returned = win32
            .dispatch("msvcrt.dll", "setlocale", &[0, requested])
            .unwrap();
        assert_eq!(get(&win32, returned), "C");
        let query = win32.dispatch("msvcrt.dll", "setlocale", &[0, 0]).unwrap();
        assert_eq!(get(&win32, query), "C");

        let handler = 0x1234u64;
        assert_eq!(win32.dispatch("msvcrt.dll", "signal", &[2, handler]), Some(0));
        assert_eq!(win32.dispatch("msvcrt.dll", "signal", &[2, 0]), Some(handler));

        assert_eq!(win32.dispatch("msvcrt.dll", "_tzset", &[]), Some(0));
        let tzname0 = win32.memory.read_u64(win32.crt_scratch + 0x3e0).unwrap();
        assert_eq!(get(&win32, tzname0), "UTC");
    }

    #[test]
    fn multibyte_codecs_roundtrip() {
        let mut win32 = setup(GuestArch::X64);
        let input = SCRATCH;
        put(&mut win32, input, "h");
        let out = SCRATCH + 0x200;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "mbrtowc", &[out, input, 4, 0]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u16(out).unwrap(), u16::from(b'h'));

        let wide = SCRATCH + 0x300;
        win32.memory.write_u16(wide, 0x00e9).unwrap(); // e-acute
        let encoded = SCRATCH + 0x400;
        let written = win32
            .dispatch("msvcrt.dll", "wcrtomb", &[encoded, 0x00e9, 0])
            .unwrap();
        assert_eq!(written, 2);
        assert_eq!(win32.memory.read_u8(encoded).unwrap(), 0xc3);
        assert_eq!(win32.memory.read_u8(encoded + 1).unwrap(), 0xa9);
        // Decoding the two-byte sequence returns the original code point.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "mbrtowc", &[out, encoded, 4, 0]),
            Some(2)
        );
        assert_eq!(win32.memory.read_u16(out).unwrap(), 0x00e9);
    }

    #[test]
    fn putenv_updates_the_environment() {
        let mut win32 = setup(GuestArch::X64);
        let assignment = SCRATCH;
        put(&mut win32, assignment, "NEX_CRT=42");
        assert_eq!(win32.dispatch("msvcrt.dll", "_putenv", &[assignment]), Some(0));
        assert_eq!(win32.env.get("NEX_CRT"), Some("42"));
        put(&mut win32, assignment, "NEX_CRT=");
        assert_eq!(win32.dispatch("msvcrt.dll", "_putenv", &[assignment]), Some(0));
        assert_eq!(win32.env.get("NEX_CRT"), None);
    }

    #[test]
    fn strftime_formats_tm_fields() {
        let mut win32 = setup(GuestArch::X64);
        let tm = SCRATCH + 0x800;
        // 2024-01-02 03:04:05, Tuesday (wday 2, yday 1).
        for (index, value) in [5, 4, 3, 2, 0, 124, 2, 1, 0].iter().enumerate() {
            win32
                .memory
                .write_u32(tm + index as u64 * 4, *value)
                .unwrap();
        }
        let fmt = SCRATCH;
        put(&mut win32, fmt, "%Y-%m-%d %H:%M:%S %a");
        let out = SCRATCH + 0x100;
        let written = win32
            .dispatch("msvcrt.dll", "strftime", &[out, 64, fmt, tm])
            .unwrap();
        assert_eq!(get(&win32, out), "2024-01-02 03:04:05 Tue");
        assert_eq!(written, 23);
        // Too small: returns 0 and leaves no partial output.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "strftime", &[out, 4, fmt, tm]),
            Some(0)
        );
    }

    #[test]
    fn localeconv_reports_c_locale_fields() {
        let mut win32 = setup(GuestArch::X64);
        let lconv = win32.dispatch("msvcrt.dll", "localeconv", &[]).unwrap();
        assert_ne!(lconv, 0);
        let decimal = win32.memory.read_u64(lconv).unwrap();
        assert_eq!(get(&win32, decimal), ".");
        let thousands = win32.memory.read_u64(lconv + 8).unwrap();
        assert_eq!(get(&win32, thousands), ",");
    }

    #[test]
    fn parameter_handlers_are_swappable() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_set_invalid_parameter_handler", &[0x1111]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_set_invalid_parameter_handler", &[0x2222]),
            Some(0x1111)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_set_new_mode", &[1]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_set_new_mode", &[0]),
            Some(1)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_set_abort_behavior", &[0x2, 0x3]),
            Some(0)
        );
        assert_eq!(win32.crt.abort_behavior, 0x2);
    }

    fn sandbox_root(tag: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("nexarch-crt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn put_bytes(win32: &mut Win32, address: u64, bytes: &[u8]) {
        win32.memory.write(address, bytes).unwrap();
    }

    fn put_wide(win32: &mut Win32, address: u64, text: &str) {
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        write_wide(win32, address, &units);
    }

    #[test]
    fn integer_to_ascii_family() {
        let mut win32 = setup(GuestArch::X64);
        let buffer = SCRATCH;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_itoa", &[(-42i64) as u64, buffer, 10]),
            Some(buffer)
        );
        assert_eq!(get(&win32, buffer), "-42");
        // Non-decimal radix formats the 32-bit pattern unsigned.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_ltoa", &[u64::from(u32::MAX), buffer, 16]),
            Some(buffer)
        );
        assert_eq!(get(&win32, buffer), "ffffffff");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_ultoa", &[u64::from(u32::MAX), buffer, 10]),
            Some(buffer)
        );
        assert_eq!(get(&win32, buffer), "4294967295");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_i64toa", &[i64::MIN as u64, buffer, 10]),
            Some(buffer)
        );
        assert_eq!(get(&win32, buffer), "-9223372036854775808");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_ui64toa", &[u64::MAX, buffer, 2]),
            Some(buffer)
        );
        assert_eq!(get(&win32, buffer), "1".repeat(64));
        // Out-of-range radix reports failure instead of writing.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_itoa", &[1, buffer, 1]),
            Some(0)
        );
    }

    #[test]
    fn string_case_reverse_and_tokenizing() {
        let mut win32 = setup(GuestArch::X64);
        let text = SCRATCH;
        put(&mut win32, text, "Hello World");
        assert_eq!(win32.dispatch("msvcrt.dll", "_strlwr", &[text]), Some(text));
        assert_eq!(get(&win32, text), "hello world");
        assert_eq!(win32.dispatch("msvcrt.dll", "_strupr", &[text]), Some(text));
        assert_eq!(get(&win32, text), "HELLO WORLD");
        assert_eq!(win32.dispatch("msvcrt.dll", "_strrev", &[text]), Some(text));
        assert_eq!(get(&win32, text), "DLROW OLLEH");

        let source = SCRATCH + 0x100;
        put(&mut win32, source, "a,b;c");
        let delimiters = SCRATCH + 0x200;
        put(&mut win32, delimiters, ",;");
        let first = win32
            .dispatch("msvcrt.dll", "strtok", &[source, delimiters])
            .unwrap();
        assert_eq!(get(&win32, first), "a");
        let second = win32
            .dispatch("msvcrt.dll", "strtok", &[0, delimiters])
            .unwrap();
        assert_eq!(get(&win32, second), "b");
        let third = win32
            .dispatch("msvcrt.dll", "strtok", &[0, delimiters])
            .unwrap();
        assert_eq!(get(&win32, third), "c");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "strtok", &[0, delimiters]),
            Some(0)
        );
    }

    #[test]
    fn assert_reports_and_aborts() {
        let mut win32 = setup(GuestArch::X64);
        let expression = SCRATCH;
        put(&mut win32, expression, "x > 0");
        let file = SCRATCH + 0x100;
        put(&mut win32, file, "main.c");
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_assert", &[expression, file, 7]),
            Some(0)
        );
        assert!(win32.exited);
        assert_eq!(win32.exit_code(), Some(3));
    }

    #[test]
    fn sopen_dup_setmode_and_positions() {
        let root = sandbox_root("sopen");
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root.clone()));
        let name = SCRATCH;
        put(&mut win32, name, "C:\\data.bin");
        let data = SCRATCH + 0x400;
        put_bytes(&mut win32, data, b"hello");
        // O_RDWR | O_CREAT | O_TRUNC, _SH_DENYNO.
        let fd = win32
            .dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_sopen", &[name, 0x0102, 0x40, 0])
            .unwrap();
        assert!(fd > 2);
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "write", &[fd, data, 5]),
            Some(5)
        );
        let stream = win32
            .dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "fdopen", &[fd, 0])
            .unwrap();
        assert_ne!(stream, 0);
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_fseeki64", &[stream, 1, 0]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_ftelli64", &[stream]),
            Some(1)
        );
        let position = SCRATCH + 0x500;
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "fgetpos", &[stream, position]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u64(position).unwrap(), 1);
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_fseeki64", &[stream, 5, 0]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "fsetpos", &[stream, position]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_ftelli64", &[stream]),
            Some(1)
        );

        // Duplicated descriptors share the sandbox file position.
        let duplicate = win32
            .dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_dup", &[fd])
            .unwrap();
        assert!(duplicate > fd);
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_lseek", &[duplicate, 3, 0]),
            Some(3)
        );
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_lseek", &[fd, 0, 1]),
            Some(3)
        );
        // _setmode reports the previous translation mode.
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_setmode", &[fd, 0x8000]),
            Some(0x4000)
        );
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_setmode", &[fd, 0x4000]),
            Some(0x8000)
        );
        let target = fd + 1000;
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_dup2", &[duplicate, target]),
            Some(target)
        );
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_lseek", &[target, 0, 1]),
            Some(3)
        );
        // Closing one duplicate keeps the shared handle alive for the rest.
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "close", &[duplicate]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "_lseek", &[fd, 0, 1]),
            Some(3)
        );
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "fclose", &[stream]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("api-ms-win-crt-stdio-l1-1-0.dll", "close", &[target]),
            Some(0)
        );
        assert_eq!(std::fs::metadata(root.join("data.bin")).unwrap().len(), 5);
    }

    #[test]
    fn x86_stream_descriptor_offset_is_used() {
        let root = sandbox_root("x86fd");
        let mut win32 = setup(GuestArch::X86);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root));
        let name = SCRATCH;
        put(&mut win32, name, "C:\\x86.bin");
        let data = SCRATCH + 0x400;
        put_bytes(&mut win32, data, b"abc");
        let fd = win32
            .dispatch("msvcrt.dll", "_open", &[name, 0x0102, 0])
            .unwrap();
        assert!(fd > 2);
        assert_eq!(
            win32.dispatch("msvcrt.dll", "write", &[fd, data, 3]),
            Some(3)
        );
        let stream = win32.dispatch("msvcrt.dll", "fdopen", &[fd, 0]).unwrap();
        // x86 FILE keeps _fd at +16.
        assert_eq!(win32.memory.read_u32(stream + 16).unwrap(), fd as u32);
        let position = SCRATCH + 0x500;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "fgetpos", &[stream, position]),
            Some(0)
        );
        assert_eq!(win32.memory.read_u64(position).unwrap(), 3);
        // 64-bit arguments arrive as two 32-bit stack slots on x86.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_fseeki64", &[stream, 2, 0, 0]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_ftelli64", &[stream]),
            Some(2)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_lseeki64", &[fd, 1, 0, 0]),
            Some(1)
        );
        let buffer = SCRATCH + 0x600;
        assert_eq!(
            win32.dispatch(
                "msvcrt.dll",
                "_i64toa",
                &[0xFFFF_FFFF, 0xFFFF_FFFF, buffer, 10]
            ),
            Some(buffer)
        );
        assert_eq!(get(&win32, buffer), "-1");
    }

    #[test]
    fn wfopen_and_wopen_use_wide_paths() {
        let root = sandbox_root("wfopen");
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root));
        let name = SCRATCH;
        put_wide(&mut win32, name, "C:\\wide.txt");
        let mode = SCRATCH + 0x100;
        put_wide(&mut win32, mode, "w");
        let stream = win32
            .dispatch("msvcrt.dll", "_wfopen", &[name, mode])
            .unwrap();
        assert_ne!(stream, 0);
        assert_eq!(
            win32.dispatch("msvcrt.dll", "fputc", &[u64::from(b'X'), stream]),
            Some(u64::from(b'X'))
        );
        assert_eq!(win32.dispatch("msvcrt.dll", "fclose", &[stream]), Some(0));

        let read_fd = win32.dispatch("msvcrt.dll", "_wopen", &[name, 0, 0]).unwrap();
        assert!(read_fd > 2);
        let out = SCRATCH + 0x300;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "read", &[read_fd, out, 1]),
            Some(1)
        );
        assert_eq!(win32.memory.read_u8(out).unwrap(), b'X');
        assert_eq!(win32.dispatch("msvcrt.dll", "close", &[read_fd]), Some(0));
    }

    #[test]
    fn tmpfile_creates_a_deletable_temp_file() {
        let root = sandbox_root("tmpfile");
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root.clone()));
        win32.env.set("TMP", "C:\\");
        let stream = win32.dispatch("msvcrt.dll", "tmpfile", &[]).unwrap();
        assert_ne!(stream, 0);
        assert_eq!(
            win32.dispatch("msvcrt.dll", "fputc", &[u64::from(b'Z'), stream]),
            Some(u64::from(b'Z'))
        );
        assert_eq!(win32.dispatch("msvcrt.dll", "fclose", &[stream]), Some(0));
        // FILE_FLAG_DELETE_ON_CLOSE removed the temp file on close.
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn tmpnam_tempnam_and_kbhit() {
        let root = sandbox_root("tmpnam");
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root.clone()));
        win32.env.set("TMP", "C:\\");
        let buffer = SCRATCH;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "tmpnam", &[buffer]),
            Some(buffer)
        );
        let first_name = get(&win32, buffer);
        assert!(first_name.starts_with("C:\\"));
        let internal = win32.dispatch("msvcrt.dll", "tmpnam", &[0]).unwrap();
        assert_ne!(internal, 0);
        assert_ne!(get(&win32, internal), first_name);
        let dir = SCRATCH + 0x100;
        put(&mut win32, dir, "C:\\sub");
        let prefix = SCRATCH + 0x200;
        put(&mut win32, prefix, "abc");
        let name = win32
            .dispatch("msvcrt.dll", "_tempnam", &[dir, prefix])
            .unwrap();
        assert!(get(&win32, name).starts_with("C:\\sub\\abc"));

        // _kbhit reports unread stdin bytes: redirect a file onto fd 0.
        std::fs::write(root.join("keys.bin"), b"xy").unwrap();
        let path = SCRATCH + 0x300;
        put(&mut win32, path, "C:\\keys.bin");
        let fd = win32.dispatch("msvcrt.dll", "_open", &[path, 0, 0]).unwrap();
        assert_eq!(win32.dispatch("msvcrt.dll", "_dup2", &[fd, 0]), Some(0));
        assert_eq!(win32.dispatch("msvcrt.dll", "_kbhit", &[]), Some(1));
        let out = SCRATCH + 0x400;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "read", &[0, out, 2]),
            Some(2)
        );
        assert_eq!(win32.dispatch("msvcrt.dll", "_kbhit", &[]), Some(0));
    }

    #[test]
    fn locking_tracks_byte_ranges_per_descriptor() {
        let root = sandbox_root("locking");
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root));
        let name = SCRATCH;
        put(&mut win32, name, "C:\\lock.bin");
        let first = win32
            .dispatch("msvcrt.dll", "_sopen", &[name, 0x0102, 0x40, 0])
            .unwrap();
        let second = win32
            .dispatch("msvcrt.dll", "_sopen", &[name, 0x0102, 0x40, 0])
            .unwrap();
        assert_ne!(first, second);
        // _LK_LOCK on [0,4), then a conflicting exclusive lock fails.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_locking", &[first, 1, 4]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_locking", &[second, 3, 4]),
            Some(u64::MAX)
        );
        assert_eq!(win32.crt_errno(), 13);
        // Unlock, then the second descriptor can take the range.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_locking", &[first, 0, 4]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_locking", &[second, 3, 4]),
            Some(0)
        );
        // Every _LK_* lock is exclusive on Windows: a second lock on the
        // same range conflicts even through another descriptor.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_locking", &[first, 2, 4]),
            Some(u64::MAX)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_locking", &[first, 1, 4]),
            Some(u64::MAX)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_locking", &[second, 0, 4]),
            Some(0)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_locking", &[0xdead, 3, 4]),
            Some(u64::MAX)
        );
    }

    #[test]
    fn system_and_spawn_fail_when_no_child_can_run() {
        let mut win32 = setup(GuestArch::X64);
        let command = SCRATCH;
        put(&mut win32, command, "echo hi");
        assert_eq!(win32.dispatch("msvcrt.dll", "system", &[0]), Some(0));
        assert_eq!(
            win32.dispatch("msvcrt.dll", "system", &[command]),
            Some(u64::MAX)
        );
        assert_eq!(win32.crt_errno(), 2);
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_spawnv", &[0, command, 0]),
            Some(u64::MAX)
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_execv", &[command, 0]),
            Some(u64::MAX)
        );
    }

    #[test]
    fn clearerr_resets_the_eof_indicator() {
        let root = sandbox_root("clearerr");
        std::fs::write(root.join("short.txt"), b"Q").unwrap();
        let mut win32 = setup(GuestArch::X64);
        win32.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", root));
        let name = SCRATCH;
        put(&mut win32, name, "C:\\short.txt");
        let fd = win32.dispatch("msvcrt.dll", "_open", &[name, 0, 0]).unwrap();
        let stream = win32.dispatch("msvcrt.dll", "fdopen", &[fd, 0]).unwrap();
        assert_eq!(
            win32.dispatch("msvcrt.dll", "fgetc", &[stream]),
            Some(u64::from(b'Q'))
        );
        assert_eq!(
            win32.dispatch("msvcrt.dll", "fgetc", &[stream]),
            Some(u64::MAX)
        );
        assert_eq!(win32.dispatch("msvcrt.dll", "feof", &[stream]), Some(1));
        assert_eq!(win32.dispatch("msvcrt.dll", "clearerr", &[stream]), Some(0));
        assert_eq!(win32.dispatch("msvcrt.dll", "feof", &[stream]), Some(0));
        // Reading at EOF sets the indicator again.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "fgetc", &[stream]),
            Some(u64::MAX)
        );
        assert_eq!(win32.dispatch("msvcrt.dll", "feof", &[stream]), Some(1));
    }

    #[test]
    fn cwait_reports_child_process_state() {
        let mut win32 = setup(GuestArch::X64);
        let exe = SCRATCH;
        put(&mut win32, exe, "C:\\guest.exe");
        let info = SCRATCH + 0x200;
        assert_eq!(
            win32.dispatch(
                "kernel32.dll",
                "CreateProcessA",
                &[exe, 0, 0, 0, 0, 0, 0, 0, 0, info]
            ),
            Some(1)
        );
        let process_handle = win32.memory.read_u64(info).unwrap();
        let pid = win32.memory.read_u32(info + 16).unwrap();
        let status = SCRATCH + 0x300;
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_cwait", &[status, process_handle, 0]),
            Some(u64::MAX)
        );
        assert_eq!(win32.crt_errno(), 11);
        assert!(win32.complete_child_process(pid, 7));
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_cwait", &[status, process_handle, 0]),
            Some(u64::from(pid))
        );
        assert_eq!(win32.memory.read_u32(status).unwrap(), 7);
        // Unknown handles report ECHILD.
        assert_eq!(
            win32.dispatch("msvcrt.dll", "_cwait", &[status, 0xdead, 0]),
            Some(u64::MAX)
        );
        assert_eq!(win32.crt_errno(), 10);
    }
}
