//! C `printf`/`scanf` formatting engine for the CRT shim.
//!
//! The Windows CRT passes variadic arguments through a `va_list` that is a
//! plain byte pointer on both ABIs: on Win64 the caller spills the four
//! general-purpose argument registers into the home area and *duplicates*
//! floating-point arguments into the corresponding integer slot; on x86 every
//! argument lives on the stack. [`VaCursor`] walks that slot stream, preferring
//! the captured XMM registers for floating-point conversions on x64.
//!
//! The formatter implements the full conversion surface (`%d %i %u %x %X %o
//! %c %s %p %f %e %g %a %n`, flags, width, precision, `*`, length modifiers
//! and the MSVC `I`/`w` extensions) with correctly-rounded floating-point
//! output (Rust's decimal formatter is exact, then C's exponent shape is
//! applied on top). The scanner implements `%d %i %u %x %o %c %s %[ %p
//! %f %e %g %a %n` with suppression, width and length modifiers.
//!
//! Wide-character formatting is approximated: the wide format is decoded to
//! text, `%s`/`%c` follow the MSVC wide/narrow rules and the result is
//! encoded back to UTF-16 by the caller. Width counts characters for wide
//! output and bytes for narrow output.

#![allow(clippy::cast_possible_wrap)]

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::Win32;

const MAX_STRING: usize = 16 * 1024;
const XMM_ARG_REGS: usize = 4;

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Variadic argument cursor
// ---------------------------------------------------------------------------

enum VaSource {
    /// Argument slots captured from the API call, as little-endian bytes.
    Slots(Vec<u8>),
    /// A guest `va_list`: a pointer to the argument slot stream.
    Guest(u64),
}

/// Positional reader over a variadic argument list.
pub struct VaCursor {
    arch: GuestArch,
    source: VaSource,
    offset: u64,
    xmm: [u128; XMM_ARG_REGS],
    fp_used: usize,
    prefer_xmm: bool,
}

impl VaCursor {
    /// Cursor over the arguments captured for a direct API call. The first
    /// `named_int_args` slots belong to the named parameters and are skipped.
    #[must_use]
    pub fn for_call(win32: &Win32, args: &[u64], named_int_args: usize) -> Self {
        let arch = win32.arch();
        let stride = if arch == GuestArch::X64 { 8 } else { 4 };
        let mut bytes = Vec::with_capacity(args.len() * stride);
        for value in args {
            bytes.extend_from_slice(&value.to_le_bytes()[..stride]);
        }
        Self {
            arch,
            source: VaSource::Slots(bytes),
            offset: (named_int_args * stride) as u64,
            xmm: win32.crt_xmm(),
            fp_used: 0,
            prefer_xmm: arch == GuestArch::X64,
        }
    }

    /// Cursor over a guest `va_list` (pointer to the slot stream).
    #[must_use]
    pub fn for_va_list(win32: &Win32, pointer: u64) -> Self {
        Self {
            arch: win32.arch(),
            source: VaSource::Guest(pointer),
            offset: 0,
            xmm: win32.crt_xmm(),
            fp_used: 0,
            prefer_xmm: false,
        }
    }

    fn read(&mut self, win32: &Win32, count: usize) -> Vec<u8> {
        match &self.source {
            VaSource::Slots(bytes) => {
                let start = self.offset as usize;
                let mut out = vec![0u8; count];
                for (i, slot) in out.iter_mut().enumerate() {
                    if let Some(byte) = bytes.get(start + i) {
                        *slot = *byte;
                    }
                }
                self.offset += count as u64;
                out
            }
            VaSource::Guest(base) => {
                let address = base.wrapping_add(self.offset);
                let mut out = vec![0u8; count];
                for (i, slot) in out.iter_mut().enumerate() {
                    *slot = win32.memory.read_u8(address + i as u64).unwrap_or(0);
                }
                self.offset += count as u64;
                out
            }
        }
    }

    fn next_slot(&mut self, win32: &Win32) -> u64 {
        match self.arch {
            GuestArch::X64 => u64::from_le_bytes(self.read(win32, 8).try_into().unwrap_or([0; 8])),
            GuestArch::X86 => u64::from(u32::from_le_bytes(
                self.read(win32, 4).try_into().unwrap_or([0; 4]),
            )),
        }
    }

    /// Next integer/pointer argument (register width on x64, 32-bit on x86).
    pub fn next_int(&mut self, win32: &Win32) -> u64 {
        self.next_slot(win32)
    }

    /// Next pointer argument (same slot width as an integer).
    pub fn next_pointer(&mut self, win32: &Win32) -> u64 {
        self.next_slot(win32)
    }

    /// Next 64-bit integer argument (`%lld`, `%I64d`, ...).
    pub fn next_long_long(&mut self, win32: &Win32) -> u64 {
        u64::from_le_bytes(self.read(win32, 8).try_into().unwrap_or([0; 8]))
    }

    /// Next `double` argument. On x64 the value is taken from the captured
    /// XMM registers while they last (the integer slot is still consumed);
    /// otherwise it is read from the slot stream.
    pub fn next_double(&mut self, win32: &Win32) -> f64 {
        if self.prefer_xmm && self.fp_used < self.xmm.len() {
            let value = f64::from_bits(self.xmm[self.fp_used] as u64);
            self.fp_used += 1;
            let slot = f64::from_bits(u64::from_le_bytes(
                self.read(win32, 8).try_into().unwrap_or([0; 8]),
            ));
            // A zero XMM slot is indistinguishable from an unset register;
            // in that case trust the (duplicated) integer slot instead.
            return if value.to_bits() != 0 { value } else { slot };
        }
        f64::from_bits(u64::from_le_bytes(
            self.read(win32, 8).try_into().unwrap_or([0; 8]),
        ))
    }
}

// ---------------------------------------------------------------------------
// printf
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)]
struct Flags {
    minus: bool,
    plus: bool,
    space: bool,
    hash: bool,
    zero: bool,
}

#[derive(Clone, Copy)]
enum Count {
    Star,
    Fixed(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Length {
    Default,
    Hh,
    H,
    L,
    Ll,
    LongDouble,
    J,
    Z,
    T,
    W,
    I,
    I32,
    I64,
}

struct Spec {
    flags: Flags,
    width: Option<Count>,
    precision: Option<Count>,
    length: Length,
    conversion: u8,
}

fn parse_spec(fmt: &[u8], index: &mut usize) -> Option<Spec> {
    let mut flags = Flags::default();
    while *index < fmt.len() {
        match fmt[*index] {
            b'-' => flags.minus = true,
            b'+' => flags.plus = true,
            b' ' => flags.space = true,
            b'#' => flags.hash = true,
            b'0' => flags.zero = true,
            _ => break,
        }
        *index += 1;
    }
    let mut width = None;
    if fmt.get(*index) == Some(&b'*') {
        width = Some(Count::Star);
        *index += 1;
    } else {
        let start = *index;
        while fmt.get(*index).is_some_and(u8::is_ascii_digit) {
            *index += 1;
        }
        if *index > start {
            width = Some(Count::Fixed(parse_count(&fmt[start..*index])));
        }
    }
    let mut precision = None;
    if fmt.get(*index) == Some(&b'.') {
        *index += 1;
        if fmt.get(*index) == Some(&b'*') {
            precision = Some(Count::Star);
            *index += 1;
        } else {
            let start = *index;
            while fmt.get(*index).is_some_and(u8::is_ascii_digit) {
                *index += 1;
            }
            precision = Some(Count::Fixed(if *index > start {
                parse_count(&fmt[start..*index])
            } else {
                0
            }));
        }
    }
    let length = parse_length(fmt, index);
    let conversion = *fmt.get(*index)?;
    *index += 1;
    Some(Spec {
        flags,
        width,
        precision,
        length,
        conversion,
    })
}

/// Cap for guest-supplied field width/precision: `"%2147483647d"`
/// otherwise makes the formatter allocate gigabytes of padding.
const MAX_FIELD_COUNT: usize = 1 << 20;

fn parse_count(digits: &[u8]) -> usize {
    digits
        .iter()
        .fold(0usize, |value, digit| {
            value
                .saturating_mul(10)
                .saturating_add(usize::from(digit - b'0'))
        })
        .min(MAX_FIELD_COUNT)
}

fn parse_length(fmt: &[u8], index: &mut usize) -> Length {
    match fmt.get(*index) {
        Some(b'h') => {
            *index += 1;
            if fmt.get(*index) == Some(&b'h') {
                *index += 1;
                Length::Hh
            } else {
                Length::H
            }
        }
        Some(b'l') => {
            *index += 1;
            if fmt.get(*index) == Some(&b'l') {
                *index += 1;
                Length::Ll
            } else {
                Length::L
            }
        }
        Some(b'L') => {
            *index += 1;
            Length::LongDouble
        }
        Some(b'j') => {
            *index += 1;
            Length::J
        }
        Some(b'z') => {
            *index += 1;
            Length::Z
        }
        Some(b't') => {
            *index += 1;
            Length::T
        }
        Some(b'w') => {
            *index += 1;
            Length::W
        }
        Some(b'I') => {
            *index += 1;
            if fmt.get(*index) == Some(&b'6') && fmt.get(*index + 1) == Some(&b'4') {
                *index += 2;
                Length::I64
            } else if fmt.get(*index) == Some(&b'3') && fmt.get(*index + 1) == Some(&b'2') {
                *index += 2;
                Length::I32
            } else {
                Length::I
            }
        }
        _ => Length::Default,
    }
}

fn display_units(bytes: &[u8], wide: bool) -> usize {
    if wide {
        String::from_utf8_lossy(bytes).chars().count()
    } else {
        bytes.len()
    }
}

fn push_fill(out: &mut Vec<u8>, fill: u8, count: usize) {
    out.extend(std::iter::repeat_n(fill, count));
}

fn push_padded(out: &mut Vec<u8>, body: &[u8], width: Option<usize>, left: bool, wide: bool) {
    let units = display_units(body, wide);
    if let Some(width) = width {
        if units < width {
            let fill = width - units;
            if left {
                out.extend_from_slice(body);
                push_fill(out, b' ', fill);
            } else {
                push_fill(out, b' ', fill);
                out.extend_from_slice(body);
            }
            return;
        }
    }
    out.extend_from_slice(body);
}

fn to_digits(value: u64, radix: u32, upper: bool) -> String {
    let alphabet = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    let mut rest = value;
    while rest != 0 {
        digits.push(alphabet[(rest % u64::from(radix)) as usize]);
        rest /= u64::from(radix);
    }
    digits.reverse();
    String::from_utf8_lossy(&digits).into_owned()
}

#[allow(clippy::too_many_arguments)]
fn render_integer(
    out: &mut Vec<u8>,
    magnitude: u64,
    radix: u32,
    upper: bool,
    negative: bool,
    flags: Flags,
    width: Option<usize>,
    precision: Option<usize>,
    prefix: &str,
    left: bool,
) {
    let mut digits = to_digits(magnitude, radix, upper);
    if precision == Some(0) && magnitude == 0 {
        digits.clear();
    }
    let sign = if negative {
        "-"
    } else if flags.plus {
        "+"
    } else if flags.space {
        " "
    } else {
        ""
    };
    let head = format!("{sign}{prefix}");
    let zeros = precision.unwrap_or(0).saturating_sub(digits.len());
    let total = head.len() + zeros + digits.len();
    let fill = width.unwrap_or(0).saturating_sub(total);
    if left {
        out.extend_from_slice(head.as_bytes());
        push_fill(out, b'0', zeros);
        out.extend_from_slice(digits.as_bytes());
        push_fill(out, b' ', fill);
    } else if flags.zero && precision.is_none() {
        out.extend_from_slice(head.as_bytes());
        push_fill(out, b'0', fill + zeros);
        out.extend_from_slice(digits.as_bytes());
    } else {
        push_fill(out, b' ', fill);
        out.extend_from_slice(head.as_bytes());
        push_fill(out, b'0', zeros);
        out.extend_from_slice(digits.as_bytes());
    }
}

fn signed_value(raw: u64, length: Length, arch: GuestArch) -> i64 {
    match length {
        Length::Hh => i64::from(raw as u8 as i8),
        Length::H | Length::W => i64::from(raw as u16 as i16),
        Length::L | Length::I32 | Length::LongDouble | Length::Default => {
            i64::from(raw as u32 as i32)
        }
        Length::Ll | Length::J | Length::I64 => raw as i64,
        Length::Z | Length::T | Length::I => match arch {
            GuestArch::X64 => raw as i64,
            GuestArch::X86 => i64::from(raw as u32 as i32),
        },
    }
}

fn unsigned_value(raw: u64, length: Length, arch: GuestArch) -> u64 {
    match length {
        Length::Hh => u64::from(raw as u8),
        Length::H | Length::W => u64::from(raw as u16),
        Length::L | Length::I32 | Length::LongDouble | Length::Default => {
            u64::from(raw as u32)
        }
        Length::Ll | Length::J | Length::I64 => raw,
        Length::Z | Length::T | Length::I => match arch {
            GuestArch::X64 => raw,
            GuestArch::X86 => u64::from(raw as u32),
        },
    }
}

fn read_c_bytes(win32: &Win32, pointer: u64, limit: usize) -> Vec<u8> {
    if pointer == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..limit as u64 {
        match win32.memory.read_u8(pointer + i) {
            Ok(0) | Err(_) => break,
            Ok(byte) => out.push(byte),
        }
    }
    out
}

fn read_w_units(win32: &Win32, pointer: u64, limit: usize) -> Vec<u16> {
    if pointer == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..limit as u64 {
        match win32.memory.read_u16(pointer + i * 2) {
            Ok(0) | Err(_) => break,
            Ok(unit) => out.push(unit),
        }
    }
    out
}

fn format_exp(magnitude: f64, precision: usize, upper: bool) -> String {
    let text = format!("{magnitude:.precision$e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let marker = if upper { 'E' } else { 'e' };
    format!(
        "{mantissa}{marker}{}{:02}",
        if exponent < 0 { '-' } else { '+' },
        exponent.unsigned_abs()
    )
}

fn strip_fraction_zeros(text: &str) -> String {
    if !text.contains('.') {
        return text.to_owned();
    }
    let trimmed = text.trim_end_matches('0');
    trimmed.trim_end_matches('.').to_owned()
}

fn format_general(magnitude: f64, precision: usize, upper: bool, hash: bool) -> String {
    let significant = precision.max(1);
    let rounded = format!("{magnitude:.*e}", significant - 1);
    let exponent: i32 = rounded
        .split_once('e')
        .and_then(|(_, exp)| exp.parse().ok())
        .unwrap_or(0);
    if exponent >= -4 && i64::from(exponent) < i64::try_from(significant).unwrap_or(i64::MAX) {
        let decimals = (significant as i32 - 1 - exponent).max(0) as usize;
        let text = format!("{magnitude:.decimals$}");
        if hash {
            text
        } else {
            strip_fraction_zeros(&text)
        }
    } else {
        let (mantissa, _) = rounded.split_once('e').unwrap_or((&rounded, ""));
        let mantissa = if hash {
            mantissa.to_owned()
        } else {
            strip_fraction_zeros(mantissa)
        };
        let marker = if upper { 'E' } else { 'e' };
        format!(
            "{mantissa}{marker}{}{:02}",
            if exponent < 0 { '-' } else { '+' },
            exponent.unsigned_abs()
        )
    }
}

fn format_hex_float(magnitude: f64, precision: Option<usize>, upper: bool) -> String {
    if magnitude == 0.0 {
        return match precision {
            Some(precision) => format!("0x0.{}p+0", "0".repeat(precision)),
            None => "0x0p+0".to_owned(),
        };
    }
    let bits = magnitude.to_bits();
    let exp_field = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1u64 << 52) - 1);
    let (mut lead, mut exponent) = if exp_field == 0 {
        (0u8, -1022i32)
    } else {
        (1u8, exp_field - 1023)
    };
    // 13 hex digits cover the 52 fraction bits exactly.
    let mut digits: Vec<u8> = (0..13)
        .map(|i| ((fraction >> (52 - 4 * (i + 1))) & 0xf) as u8)
        .collect();
    let round_up = match precision {
        Some(precision) if precision < digits.len() => {
            let next = digits[precision];
            let rest_nonzero = digits[precision + 1..].iter().any(|&d| d != 0);
            let keep_odd = precision > 0 && digits[precision - 1] % 2 == 1;
            let round = next > 8 || (next == 8 && (rest_nonzero || keep_odd));
            digits.truncate(precision);
            round
        }
        Some(precision) => {
            digits.resize(precision, 0);
            false
        }
        None => {
            while digits.len() > 1 && digits.last() == Some(&0) {
                digits.pop();
            }
            false
        }
    };
    if round_up {
        let mut carry = true;
        for digit in digits.iter_mut().rev() {
            if !carry {
                break;
            }
            if *digit == 0xf {
                *digit = 0;
            } else {
                *digit += 1;
                carry = false;
            }
        }
        if carry {
            lead += 1;
            if lead == 2 {
                lead = 1;
                exponent += 1;
            }
        }
    }
    let alphabet = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut text = String::new();
    text.push_str(if upper { "0X" } else { "0x" });
    text.push(alphabet[lead as usize] as char);
    text.push('.');
    for digit in digits {
        text.push(alphabet[digit as usize] as char);
    }
    text.push(if upper { 'P' } else { 'p' });
    text.push(if exponent < 0 { '-' } else { '+' });
    text.push_str(&exponent.unsigned_abs().to_string());
    text
}

#[allow(clippy::too_many_lines)]
fn convert(win32: &mut Win32, spec: &Spec, cursor: &mut VaCursor, wide: bool, out: &mut Vec<u8>) {
    let mut star_left = false;
    let width = match spec.width {
        Some(Count::Star) => {
            let value = cursor.next_int(win32) as u32 as i32;
            if value < 0 {
                star_left = true;
            }
            Some(value.unsigned_abs() as usize)
        }
        Some(Count::Fixed(value)) => Some(value),
        None => None,
    };
    let left = spec.flags.minus || star_left;
    let precision = match spec.precision {
        Some(Count::Star) => {
            let value = cursor.next_int(win32) as u32 as i32;
            if value < 0 { None } else { Some(value as usize) }
        }
        Some(Count::Fixed(value)) => Some(value),
        None => None,
    };
    let flags = Flags {
        minus: left,
        ..spec.flags
    };
    let arch = win32.arch();
    match spec.conversion {
        b'%' => out.push(b'%'),
        b'n' => {
            let pointer = cursor.next_pointer(win32);
            let count = display_units(out, wide) as u64;
            write_count(win32, pointer, spec.length, count);
        }
        b'c' | b'C' => {
            let value = cursor.next_int(win32) as u32;
            let mut wide_arg = match spec.length {
                Length::H => false,
                Length::L | Length::W => true,
                _ => wide,
            };
            if spec.conversion == b'C' {
                wide_arg = !wide_arg;
            }
            let piece: Vec<u8> = if wide_arg {
                char::from_u32(value & 0xffff)
                    .unwrap_or('\u{fffd}')
                    .to_string()
                    .into_bytes()
            } else {
                vec![(value & 0xff) as u8]
            };
            push_padded(out, &piece, width, left, wide);
        }
        b's' | b'S' => {
            let pointer = cursor.next_pointer(win32);
            let mut wide_arg = match spec.length {
                Length::H => false,
                Length::L | Length::W => true,
                _ => wide,
            };
            if spec.conversion == b'S' {
                wide_arg = !wide_arg;
            }
            let limit = precision.unwrap_or(MAX_STRING);
            let piece: Vec<u8> = if pointer == 0 {
                b"(null)".to_vec()
            } else if wide_arg {
                let units = read_w_units(win32, pointer, limit);
                String::from_utf16_lossy(&units).into_bytes()
            } else {
                read_c_bytes(win32, pointer, limit)
            };
            push_padded(out, &piece, width, left, wide);
        }
        b'd' | b'i' => {
            let raw = read_signed_arg(cursor, win32, spec.length);
            let value = signed_value(raw, spec.length, arch);
            render_integer(
                out,
                value.unsigned_abs(),
                10,
                false,
                value < 0,
                flags,
                width,
                precision,
                "",
                left,
            );
        }
        b'u' => {
            let raw = read_signed_arg(cursor, win32, spec.length);
            let value = unsigned_value(raw, spec.length, arch);
            render_integer(out, value, 10, false, false, flags, width, precision, "", left);
        }
        b'x' | b'X' => {
            let raw = read_signed_arg(cursor, win32, spec.length);
            let value = unsigned_value(raw, spec.length, arch);
            let upper = spec.conversion == b'X';
            let prefix = if flags.hash && value != 0 {
                if upper { "0X" } else { "0x" }
            } else {
                ""
            };
            render_integer(out, value, 16, upper, false, flags, width, precision, prefix, left);
        }
        b'o' => {
            let raw = read_signed_arg(cursor, win32, spec.length);
            let value = unsigned_value(raw, spec.length, arch);
            let prefix = if flags.hash && (value != 0 || precision.is_none()) {
                "0"
            } else {
                ""
            };
            render_integer(out, value, 8, false, false, flags, width, precision, prefix, left);
        }
        b'p' => {
            let pointer = cursor.next_pointer(win32);
            let digits = if arch == GuestArch::X64 { 16 } else { 8 };
            let pflags = Flags {
                zero: true,
                ..flags
            };
            render_integer(out, pointer, 16, true, false, pflags, width, Some(digits), "", left);
        }
        b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
            let value = cursor.next_double(win32);
            render_float(out, spec, value, width, precision, left);
        }
        other => {
            out.push(b'%');
            out.push(other);
        }
    }
}

fn read_signed_arg(cursor: &mut VaCursor, win32: &Win32, length: Length) -> u64 {
    match length {
        Length::Ll | Length::J | Length::I64 => cursor.next_long_long(win32),
        Length::Z | Length::T | Length::I => cursor.next_pointer(win32),
        _ => cursor.next_int(win32),
    }
}

fn write_count(win32: &mut Win32, pointer: u64, length: Length, count: u64) {
    if pointer == 0 {
        return;
    }
    let arch = win32.arch();
    let _ = match length {
        Length::Hh => win32.memory.write_u8(pointer, count as u8),
        Length::H | Length::W => win32.memory.write_u16(pointer, count as u16),
        Length::L | Length::I32 | Length::LongDouble | Length::Default => {
            win32.memory.write_u32(pointer, count as u32)
        }
        Length::Ll | Length::J | Length::I64 => win32.memory.write_u64(pointer, count),
        Length::Z | Length::T | Length::I => match arch {
            GuestArch::X64 => win32.memory.write_u64(pointer, count),
            GuestArch::X86 => win32.memory.write_u32(pointer, count as u32),
        },
    };
}

fn render_float(
    out: &mut Vec<u8>,
    spec: &Spec,
    value: f64,
    width: Option<usize>,
    precision: Option<usize>,
    left: bool,
) {
    let conversion = spec.conversion.to_ascii_lowercase();
    let upper = spec.conversion.is_ascii_uppercase();
    let given_precision = precision;
    let precision = precision.unwrap_or(6);
    let (sign, body, finite) = if value.is_nan() {
        (
            String::new(),
            if upper { "NAN" } else { "nan" }.to_owned(),
            false,
        )
    } else if value.is_infinite() {
        let mut sign = String::new();
        if value.is_sign_negative() {
            sign.push('-');
        } else if spec.flags.plus {
            sign.push('+');
        } else if spec.flags.space {
            sign.push(' ');
        }
        (sign, if upper { "INF" } else { "inf" }.to_owned(), false)
    } else {
        let mut sign = String::new();
        if value.is_sign_negative() {
            sign.push('-');
        } else if spec.flags.plus {
            sign.push('+');
        } else if spec.flags.space {
            sign.push(' ');
        }
        let magnitude = value.abs();
        let body = match conversion {
            b'e' => format_exp(magnitude, precision, upper),
            b'g' => format_general(magnitude, precision, upper, spec.flags.hash),
            b'a' => format_hex_float(magnitude, given_precision, upper),
            _ => format!("{magnitude:.precision$}"),
        };
        (sign, body, true)
    };
    let total = sign.len() + body.len();
    if let Some(width) = width {
        if total < width {
            let fill = width - total;
            if left {
                out.extend_from_slice(sign.as_bytes());
                out.extend_from_slice(body.as_bytes());
                push_fill(out, b' ', fill);
            } else if spec.flags.zero && finite {
                out.extend_from_slice(sign.as_bytes());
                push_fill(out, b'0', fill);
                out.extend_from_slice(body.as_bytes());
            } else {
                push_fill(out, b' ', fill);
                out.extend_from_slice(sign.as_bytes());
                out.extend_from_slice(body.as_bytes());
            }
            return;
        }
    }
    out.extend_from_slice(sign.as_bytes());
    out.extend_from_slice(body.as_bytes());
}

/// Format `fmt` with the arguments read from `cursor`.
pub fn format(win32: &mut Win32, fmt: &[u8], cursor: &mut VaCursor, wide: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < fmt.len() {
        if fmt[index] != b'%' {
            out.push(fmt[index]);
            index += 1;
            continue;
        }
        index += 1;
        if index >= fmt.len() {
            out.push(b'%');
            break;
        }
        let Some(spec) = parse_spec(fmt, &mut index) else {
            out.push(b'%');
            break;
        };
        convert(win32, &spec, cursor, wide, &mut out);
    }
    out
}

// ---------------------------------------------------------------------------
// scanf
// ---------------------------------------------------------------------------

/// Input for the scanner: an in-memory string or a CRT stream.
trait ScanInput {
    fn get(&mut self, win32: &mut Win32) -> Option<u8>;
    fn unget(&mut self, win32: &mut Win32, byte: u8);
}

struct SliceInput {
    bytes: Vec<u8>,
    position: usize,
}

impl ScanInput for SliceInput {
    fn get(&mut self, _win32: &mut Win32) -> Option<u8> {
        let byte = self.bytes.get(self.position).copied();
        if byte.is_some() {
            self.position += 1;
        }
        byte
    }

    fn unget(&mut self, _win32: &mut Win32, _byte: u8) {
        self.position = self.position.saturating_sub(1);
    }
}

struct StreamInput {
    stream: u64,
}

impl ScanInput for StreamInput {
    fn get(&mut self, win32: &mut Win32) -> Option<u8> {
        win32.crt_stream_read_byte(self.stream)
    }

    fn unget(&mut self, win32: &mut Win32, byte: u8) {
        win32.crt_stream_unread_byte(self.stream, byte);
    }
}

fn scan_get(win32: &mut Win32, input: &mut dyn ScanInput, consumed: &mut u64) -> Option<u8> {
    let byte = input.get(win32);
    if byte.is_some() {
        *consumed += 1;
    }
    byte
}

fn scan_unget(
    win32: &mut Win32,
    input: &mut dyn ScanInput,
    consumed: &mut u64,
    byte: u8,
) {
    input.unget(win32, byte);
    *consumed = consumed.saturating_sub(1);
}

fn skip_input_space(win32: &mut Win32, input: &mut dyn ScanInput, consumed: &mut u64) {
    loop {
        match scan_get(win32, input, consumed) {
            Some(byte) if byte.is_ascii_whitespace() => {}
            Some(byte) => {
                scan_unget(win32, input, consumed, byte);
                break;
            }
            None => break,
        }
    }
}

/// Peek one input byte without consuming it.
fn scan_peek(win32: &mut Win32, input: &mut dyn ScanInput, consumed: &mut u64) -> Option<u8> {
    let byte = scan_get(win32, input, consumed)?;
    scan_unget(win32, input, consumed, byte);
    Some(byte)
}

/// Result of one `scanf` conversion.
enum ScanOutcome {
    Continue,
    MatchFailure,
    InputFailure,
}

fn store_bits(win32: &mut Win32, pointer: u64, length: Length, bits: u64) {
    if pointer == 0 {
        return;
    }
    let arch = win32.arch();
    let _ = match length {
        Length::Hh => win32.memory.write_u8(pointer, bits as u8),
        Length::H | Length::W => win32.memory.write_u16(pointer, bits as u16),
        Length::L | Length::I32 | Length::LongDouble | Length::Default => {
            win32.memory.write_u32(pointer, bits as u32)
        }
        Length::Ll | Length::J | Length::I64 => win32.memory.write_u64(pointer, bits),
        Length::Z | Length::T | Length::I => match arch {
            GuestArch::X64 => win32.memory.write_u64(pointer, bits),
            GuestArch::X86 => win32.memory.write_u32(pointer, bits as u32),
        },
    };
}

fn store_string(win32: &mut Win32, pointer: u64, text: &[u8], wide: bool) {
    if pointer == 0 {
        return;
    }
    if wide {
        let units: Vec<u16> = String::from_utf8_lossy(text)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        for (index, unit) in units.iter().enumerate() {
            let _ = win32.memory.write_u16(pointer + index as u64 * 2, *unit);
        }
    } else {
        let _ = win32.memory.write(pointer, text);
        let _ = win32.memory.write_u8(pointer + text.len() as u64, 0);
    }
}

/// Read an integer token (sign, optional `0x` prefix, digits in `radix`).
/// Returns the magnitude and whether it was negative; `None` when no digits
/// were found.
fn scan_integer_token(
    win32: &mut Win32,
    input: &mut dyn ScanInput,
    consumed: &mut u64,
    width: Option<usize>,
    radix: Option<u32>,
) -> Option<(u128, bool)> {
    let mut budget = width.unwrap_or(usize::MAX);
    let mut negative = false;
    let mut signed = false;
    let mut digits_seen = false;
    let mut value: u128 = 0;
    let mut base = radix.unwrap_or(10);
    while budget > 0 {
        let Some(byte) = scan_get(win32, input, consumed) else {
            break;
        };
        budget -= 1;
        if !signed && (byte == b'+' || byte == b'-') {
            negative = byte == b'-';
            signed = true;
            continue;
        }
        if digits_seen && !byte.is_ascii_hexdigit() {
            scan_unget(win32, input, consumed, byte);
            break;
        }
        if radix.is_none() && !digits_seen && byte == b'0' {
            // Leading zero selects octal unless an `x` follows.
            base = 8;
            digits_seen = true;
            if budget > 0 {
                let Some(next) = scan_get(win32, input, consumed) else {
                    return Some((0, negative));
                };
                budget -= 1;
                if next == b'x' || next == b'X' {
                    base = 16;
                } else {
                    scan_unget(win32, input, consumed, next);
                }
            }
            continue;
        }
        let digit = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'a'..=b'f' => u32::from(byte - b'a') + 10,
            b'A'..=b'F' => u32::from(byte - b'A') + 10,
            _ => 0,
        };
        if digit >= base {
            scan_unget(win32, input, consumed, byte);
            break;
        }
        value = value
            .saturating_mul(u128::from(base))
            .saturating_add(u128::from(digit));
        digits_seen = true;
    }
    if digits_seen {
        Some((value, negative))
    } else {
        None
    }
}

fn scan_double_token(
    win32: &mut Win32,
    input: &mut dyn ScanInput,
    consumed: &mut u64,
    width: Option<usize>,
) -> Option<(f64, usize)> {
    let limit = width.unwrap_or(512).min(512);
    let mut token: Vec<u8> = Vec::new();
    while token.len() < limit {
        let Some(byte) = scan_get(win32, input, consumed) else {
            break;
        };
        if byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'(' | b')') {
            token.push(byte);
        } else {
            scan_unget(win32, input, consumed, byte);
            break;
        }
    }
    let mut best: Option<(f64, usize)> = None;
    for end in (1..=token.len()).rev() {
        if let Some((value, used)) = parse_c_double(&token[..end]) {
            if used == end {
                best = Some((value, end));
                break;
            }
        }
    }
    let keep = best.map_or(0, |(_, used)| used);
    for byte in token[keep..].iter().rev() {
        scan_unget(win32, input, consumed, *byte);
    }
    best
}

/// Parse a C floating-point literal prefix (no leading whitespace) and return
/// the value plus the number of bytes consumed.
#[allow(clippy::too_many_lines)]
pub fn parse_c_double(text: &[u8]) -> Option<(f64, usize)> {
    let mut index = 0usize;
    let mut sign = 1.0f64;
    if let Some(&byte) = text.first() {
        if byte == b'+' || byte == b'-' {
            if byte == b'-' {
                sign = -1.0;
            }
            index = 1;
        }
    }
    let rest = &text[index..];
    let starts_with_ci = |haystack: &[u8], needle: &[u8]| {
        haystack.len() >= needle.len()
            && haystack[..needle.len()].eq_ignore_ascii_case(needle)
    };
    if starts_with_ci(rest, b"infinity") {
        return Some((sign * f64::INFINITY, index + 8));
    }
    if starts_with_ci(rest, b"inf") {
        return Some((sign * f64::INFINITY, index + 3));
    }
    if starts_with_ci(rest, b"nan") {
        let mut end = index + 3;
        if text.get(end) == Some(&b'(') {
            if let Some(close) = text[end..].iter().position(|&byte| byte == b')') {
                end += close + 1;
            }
        }
        return Some((sign * f64::NAN, end));
    }
    // Hexadecimal floating point: 0x<hex>[.<hex>][p<exp>].
    if rest.len() >= 2 && rest[0] == b'0' && matches!(rest[1], b'x' | b'X') {
        let mut cursor = index + 2;
        let mut mantissa = 0.0f64;
        let mut any = false;
        let mut exponent_adjust = 0i32;
        while cursor < text.len() && text[cursor].is_ascii_hexdigit() {
            mantissa = mantissa * 16.0 + f64::from(hex_digit(text[cursor]));
            any = true;
            cursor += 1;
        }
        if text.get(cursor) == Some(&b'.') {
            cursor += 1;
            while cursor < text.len() && text[cursor].is_ascii_hexdigit() {
                mantissa = mantissa * 16.0 + f64::from(hex_digit(text[cursor]));
                exponent_adjust -= 4;
                any = true;
                cursor += 1;
            }
        }
        if !any {
            return None;
        }
        let mut exponent = 0i32;
        if matches!(text.get(cursor), Some(b'p' | b'P')) {
            let mut scan = cursor + 1;
            let mut exponent_sign = 1i32;
            if matches!(text.get(scan), Some(b'+' | b'-')) {
                if text[scan] == b'-' {
                    exponent_sign = -1;
                }
                scan += 1;
            }
            let start = scan;
            let mut value = 0i32;
            while scan < text.len() && text[scan].is_ascii_digit() {
                value = value
                    .saturating_mul(10)
                    .saturating_add(i32::from(text[scan] - b'0'));
                scan += 1;
            }
            if scan > start {
                exponent = exponent_sign * value;
                cursor = scan;
            }
        }
        let value = sign * mantissa * 2f64.powi(exponent + exponent_adjust);
        return Some((value, cursor));
    }
    // Decimal: digits[.digits][e[+-]digits].
    let start = index;
    let mut any_digits = false;
    while index < text.len() && text[index].is_ascii_digit() {
        index += 1;
        any_digits = true;
    }
    if text.get(index) == Some(&b'.') {
        index += 1;
        while index < text.len() && text[index].is_ascii_digit() {
            index += 1;
            any_digits = true;
        }
    }
    if !any_digits {
        return None;
    }
    if matches!(text.get(index), Some(b'e' | b'E')) {
        let mut scan = index + 1;
        if matches!(text.get(scan), Some(b'+' | b'-')) {
            scan += 1;
        }
        let digits_start = scan;
        while scan < text.len() && text[scan].is_ascii_digit() {
            scan += 1;
        }
        if scan > digits_start {
            index = scan;
        }
    }
    debug_assert!(index > start);
    let number = std::str::from_utf8(&text[..index]).ok()?;
    let value: f64 = number.parse().ok()?;
    Some((value, index))
}

fn hex_digit(byte: u8) -> u32 {
    match byte {
        b'0'..=b'9' => u32::from(byte - b'0'),
        b'a'..=b'f' => u32::from(byte - b'a') + 10,
        _ => u32::from(byte - b'A') + 10,
    }
}

fn parse_scanset(fmt: &[u8], index: &mut usize) -> (bool, Vec<(u8, u8)>) {
    let mut negate = false;
    if fmt.get(*index) == Some(&b'^') {
        negate = true;
        *index += 1;
    }
    let mut ranges: Vec<(u8, u8)> = Vec::new();
    let mut first = true;
    while *index < fmt.len() {
        let byte = fmt[*index];
        if byte == b']' && !first {
            *index += 1;
            break;
        }
        first = false;
        if fmt.get(*index + 1) == Some(&b'-')
            && fmt.get(*index + 2).is_some()
            && fmt[*index + 2] != b']'
        {
            ranges.push((byte, fmt[*index + 2]));
            *index += 3;
        } else {
            ranges.push((byte, byte));
            *index += 1;
        }
    }
    (negate, ranges)
}

fn scanset_matches(ranges: &[(u8, u8)], byte: u8) -> bool {
    ranges.iter().any(|&(low, high)| byte >= low && byte <= high)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn scan_one(
    win32: &mut Win32,
    input: &mut dyn ScanInput,
    consumed: &mut u64,
    spec: &Spec,
    scanset: Option<&(bool, Vec<(u8, u8)>)>,
    suppress: bool,
    cursor: &mut VaCursor,
) -> ScanOutcome {
    let width = match spec.width {
        Some(Count::Fixed(value)) => Some(value),
        _ => None,
    };
    let conversion = spec.conversion;
    let length = spec.length;
    if conversion == b'n' {
        if !suppress {
            let pointer = cursor.next_pointer(win32);
            write_count(win32, pointer, length, *consumed);
        }
        return ScanOutcome::Continue;
    }
    let skip_space = !matches!(conversion, b'c' | b'[');
    if skip_space {
        skip_input_space(win32, input, consumed);
    }
    match conversion {
        b'c' | b'C' => {
            let count = width.unwrap_or(1);
            let mut bytes = Vec::new();
            for _ in 0..count {
                match scan_get(win32, input, consumed) {
                    Some(byte) => bytes.push(byte),
                    None => {
                        return if bytes.is_empty() {
                            ScanOutcome::InputFailure
                        } else {
                            ScanOutcome::MatchFailure
                        };
                    }
                }
            }
            if !suppress {
                let pointer = cursor.next_pointer(win32);
                if pointer != 0 {
                    if matches!(length, Length::L | Length::W) {
                        for (index, byte) in bytes.iter().enumerate() {
                            let _ = win32
                                .memory
                                .write_u16(pointer + index as u64 * 2, u16::from(*byte));
                        }
                    } else {
                        let _ = win32.memory.write(pointer, &bytes);
                    }
                }
            }
            ScanOutcome::Continue
        }
        b's' | b'S' => {
            let mut bytes = Vec::new();
            while width.is_none_or(|limit| bytes.len() < limit) {
                match scan_get(win32, input, consumed) {
                    Some(byte) if byte.is_ascii_whitespace() => {
                        scan_unget(win32, input, consumed, byte);
                        break;
                    }
                    Some(byte) => bytes.push(byte),
                    None => break,
                }
            }
            if bytes.is_empty() {
                return ScanOutcome::MatchFailure;
            }
            if !suppress {
                let pointer = cursor.next_pointer(win32);
                let wide_arg = matches!(length, Length::L | Length::W) ^ (conversion == b'S');
                store_string(win32, pointer, &bytes, wide_arg);
            }
            ScanOutcome::Continue
        }
        b'[' => {
            let Some((negate, ranges)) = scanset else {
                return ScanOutcome::MatchFailure;
            };
            let mut bytes = Vec::new();
            while width.is_none_or(|limit| bytes.len() < limit) {
                match scan_get(win32, input, consumed) {
                    Some(byte) if scanset_matches(ranges, byte) != *negate => bytes.push(byte),
                    Some(byte) => {
                        scan_unget(win32, input, consumed, byte);
                        break;
                    }
                    None => break,
                }
            }
            if bytes.is_empty() {
                return ScanOutcome::MatchFailure;
            }
            if !suppress {
                let pointer = cursor.next_pointer(win32);
                store_string(win32, pointer, &bytes, matches!(length, Length::L | Length::W));
            }
            ScanOutcome::Continue
        }
        b'd' | b'i' | b'u' | b'x' | b'X' | b'o' => {
            if scan_peek(win32, input, consumed).is_none() {
                return ScanOutcome::InputFailure;
            }
            let radix = match conversion {
                b'x' | b'X' | b'p' => Some(16),
                b'o' => Some(8),
                b'i' => None,
                _ => Some(10),
            };
            let token = scan_integer_token(win32, input, consumed, width, radix);
            let Some((magnitude, negative)) = token else {
                return ScanOutcome::MatchFailure;
            };
            if !suppress {
                let pointer = cursor.next_pointer(win32);
                let bits = if negative {
                    (0u128).wrapping_sub(magnitude) as u64
                } else {
                    magnitude as u64
                };
                store_bits(win32, pointer, length, bits);
            }
            ScanOutcome::Continue
        }
        b'p' => {
            if scan_peek(win32, input, consumed).is_none() {
                return ScanOutcome::InputFailure;
            }
            let token = scan_integer_token(win32, input, consumed, width, Some(16));
            let Some((magnitude, negative)) = token else {
                return ScanOutcome::MatchFailure;
            };
            if !suppress {
                let pointer = cursor.next_pointer(win32);
                let bits = if negative {
                    (0u128).wrapping_sub(magnitude) as u64
                } else {
                    magnitude as u64
                };
                let bits = match win32.arch() {
                    GuestArch::X64 => bits,
                    GuestArch::X86 => u64::from(bits as u32),
                };
                let arch_length = match win32.arch() {
                    GuestArch::X64 => Length::I64,
                    GuestArch::X86 => Length::Default,
                };
                store_bits(win32, pointer, arch_length, bits);
            }
            ScanOutcome::Continue
        }
        b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
            if scan_peek(win32, input, consumed).is_none() {
                return ScanOutcome::InputFailure;
            }
            let Some((value, _)) = scan_double_token(win32, input, consumed, width) else {
                return ScanOutcome::MatchFailure;
            };
            if !suppress {
                let pointer = cursor.next_pointer(win32);
                if matches!(length, Length::L | Length::LongDouble) {
                    let _ = win32.memory.write_u64(pointer, value.to_bits());
                } else {
                    let _ = win32.memory.write_u32(pointer, (value as f32).to_bits());
                }
            }
            ScanOutcome::Continue
        }
        _ => ScanOutcome::MatchFailure,
    }
}

#[allow(clippy::too_many_lines)]
fn scan_format(win32: &mut Win32, input: &mut dyn ScanInput, fmt: &[u8], cursor: &mut VaCursor) -> i32 {
    let mut assigned = 0i32;
    let mut consumed = 0u64;
    let mut index = 0usize;
    let mut input_failure = false;
    while index < fmt.len() {
        let byte = fmt[index];
        if byte.is_ascii_whitespace() {
            skip_input_space(win32, input, &mut consumed);
            index += 1;
            continue;
        }
        if byte != b'%' {
            match scan_get(win32, input, &mut consumed) {
                Some(got) if got == byte => {
                    index += 1;
                    continue;
                }
                Some(got) => {
                    scan_unget(win32, input, &mut consumed, got);
                    break;
                }
                None => {
                    input_failure = true;
                    break;
                }
            }
        }
        index += 1;
        if index >= fmt.len() {
            break;
        }
        if fmt[index] == b'%' {
            match scan_get(win32, input, &mut consumed) {
                Some(b'%') => {
                    index += 1;
                    continue;
                }
                Some(got) => {
                    scan_unget(win32, input, &mut consumed, got);
                    break;
                }
                None => {
                    input_failure = true;
                    break;
                }
            }
        }
        let mut suppress = false;
        if fmt[index] == b'*' {
            suppress = true;
            index += 1;
        }
        let mut width = None;
        let start = index;
        while fmt.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index > start {
            width = Some(parse_count(&fmt[start..index]));
        }
        let length = parse_length(fmt, &mut index);
        let Some(conversion) = fmt.get(index).copied() else {
            break;
        };
        index += 1;
        let scanset = if conversion == b'[' {
            let set = parse_scanset(fmt, &mut index);
            Some(set)
        } else {
            None
        };
        let spec = Spec {
            flags: Flags::default(),
            width: width.map(Count::Fixed),
            precision: None,
            length,
            conversion,
        };
        match scan_one(
            win32,
            input,
            &mut consumed,
            &spec,
            scanset.as_ref(),
            suppress,
            cursor,
        ) {
            ScanOutcome::Continue => {
                if !suppress && conversion != b'n' {
                    assigned += 1;
                }
            }
            ScanOutcome::MatchFailure => break,
            ScanOutcome::InputFailure => {
                input_failure = true;
                break;
            }
        }
    }
    if assigned == 0 && input_failure { -1 } else { assigned }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

fn write_result_buffer(
    win32: &mut Win32,
    buffer: u64,
    count: u64,
    text: &[u8],
    legacy: bool,
) -> u64 {
    let truncated = (-1i64) as u64;
    if buffer == 0 {
        return if legacy { truncated } else { text.len() as u64 };
    }
    let capacity = count as usize;
    if capacity == 0 {
        return if legacy { truncated } else { text.len() as u64 };
    }
    if legacy {
        if text.len() >= capacity {
            let _ = win32.memory.write(buffer, &text[..capacity]);
            truncated
        } else {
            let _ = win32.memory.write(buffer, text);
            let _ = win32.memory.write_u8(buffer + text.len() as u64, 0);
            text.len() as u64
        }
    } else {
        let written = text.len().min(capacity - 1);
        let _ = win32.memory.write(buffer, &text[..written]);
        let _ = win32.memory.write_u8(buffer + written as u64, 0);
        text.len() as u64
    }
}

fn write_secure_buffer(win32: &mut Win32, buffer: u64, count: u64, text: &[u8]) -> u64 {
    if buffer == 0 || count == 0 {
        return (-1i64) as u64;
    }
    let capacity = count as usize;
    if text.len() >= capacity {
        let _ = win32.memory.write(buffer, &vec![0u8; capacity.min(1 << 16)]);
        return (-1i64) as u64;
    }
    let _ = win32.memory.write(buffer, text);
    let _ = win32.memory.write_u8(buffer + text.len() as u64, 0);
    text.len() as u64
}

fn wide_format_text(win32: &Win32, pointer: u64) -> Vec<u8> {
    let units = read_w_units(win32, pointer, MAX_STRING);
    String::from_utf16_lossy(&units).into_bytes()
}

fn utf8_to_wide(text: &[u8]) -> Vec<u16> {
    String::from_utf8_lossy(text).encode_utf16().collect()
}

#[allow(clippy::too_many_lines)]
pub fn dispatch(win32: &mut Win32, key: &str, args: &[u64]) -> Option<u64> {
    // Exports named `__stdio_common_*` keep one underscore after the first
    // normalisation pass; the engine keys off the bare names.
    let key = key.trim_start_matches('_');
    let value = match key {
        // ------------------------------------------------------------------
        // printf family
        // ------------------------------------------------------------------
        "printf" => {
            let fmt = read_c_bytes(win32, arg(args, 0), MAX_STRING);
            let mut cursor = VaCursor::for_call(win32, args, 1);
            let text = format(win32, &fmt, &mut cursor, false);
            let stream = win32.crt_std_stream(1);
            win32.crt_stream_write(stream, &text).max(0) as u64
        }
        "vprintf" => {
            let fmt = read_c_bytes(win32, arg(args, 0), MAX_STRING);
            let mut cursor = VaCursor::for_va_list(win32, arg(args, 1));
            let text = format(win32, &fmt, &mut cursor, false);
            let stream = win32.crt_std_stream(1);
            win32.crt_stream_write(stream, &text).max(0) as u64
        }
        "fprintf" | "vfprintf" => {
            let stream = arg(args, 0);
            let fmt = read_c_bytes(win32, arg(args, 1), MAX_STRING);
            let mut cursor = if key == "fprintf" {
                VaCursor::for_call(win32, args, 2)
            } else {
                VaCursor::for_va_list(win32, arg(args, 2))
            };
            let text = format(win32, &fmt, &mut cursor, false);
            win32.crt_stream_write(stream, &text).max(0) as u64
        }
        "sprintf" | "vsprintf" => {
            let buffer = arg(args, 0);
            let fmt = read_c_bytes(win32, arg(args, 1), MAX_STRING);
            let mut cursor = if key == "sprintf" {
                VaCursor::for_call(win32, args, 2)
            } else {
                VaCursor::for_va_list(win32, arg(args, 2))
            };
            let text = format(win32, &fmt, &mut cursor, false);
            if buffer == 0 {
                (-1i32) as u32 as u64
            } else {
                let _ = win32.memory.write(buffer, &text);
                let _ = win32.memory.write_u8(buffer + text.len() as u64, 0);
                text.len() as u64
            }
        }
        "snprintf" | "snprintf_legacy" | "vsnprintf" | "vsnprintf_legacy" => {
            let legacy = key.ends_with("_legacy");
            let buffer = arg(args, 0);
            let count = arg(args, 1);
            let fmt = read_c_bytes(win32, arg(args, 2), MAX_STRING);
            let mut cursor = if key.starts_with('v') {
                VaCursor::for_va_list(win32, arg(args, 3))
            } else {
                VaCursor::for_call(win32, args, 3)
            };
            let text = format(win32, &fmt, &mut cursor, false);
            write_result_buffer(win32, buffer, count, &text, legacy)
        }
        "puts" => {
            let text = read_c_bytes(win32, arg(args, 0), MAX_STRING);
            let mut line = text.clone();
            line.push(b'\n');
            let stream = win32.crt_std_stream(1);
            let _ = win32.crt_stream_write(stream, &line);
            (text.len() + 1) as u64
        }
        "fputs" => {
            let stream = arg(args, 1);
            let text = read_c_bytes(win32, arg(args, 0), MAX_STRING);
            let written = win32.crt_stream_write(stream, &text);
            if written < 0 { u64::from(u32::MAX) } else { 0 }
        }
        "putchar" => {
            let byte = (arg(args, 0) & 0xff) as u8;
            let stream = win32.crt_std_stream(1);
            win32.crt_stream_write(stream, &[byte]).max(0) as u64
        }
        "perror" => {
            let prefix = read_c_bytes(win32, arg(args, 0), 1024);
            let code = win32.crt_errno();
            let mut line = prefix;
            if !line.is_empty() {
                line.extend_from_slice(b": ");
            }
            line.extend_from_slice(error_text(code).as_bytes());
            line.push(b'\n');
            let stream = win32.crt_std_stream(2);
            let _ = win32.crt_stream_write(stream, &line);
            0
        }
        // ------------------------------------------------------------------
        // UCRT internal stdio entry points (what real printf compiles to)
        // ------------------------------------------------------------------
        "stdio_common_vsprintf" | "stdio_common_vsprintf_s" | "stdio_common_vsnprintf_s" => {
            let options = arg(args, 0);
            let buffer = arg(args, 1);
            let count = arg(args, 2);
            let fmt = read_c_bytes(win32, arg(args, 3), MAX_STRING);
            let mut cursor = VaCursor::for_va_list(win32, arg(args, 5));
            let text = format(win32, &fmt, &mut cursor, false);
            if key.ends_with("_s") {
                write_secure_buffer(win32, buffer, count, &text)
            } else if count == u64::MAX {
                if buffer == 0 {
                    (-1i32) as u32 as u64
                } else {
                    let _ = win32.memory.write(buffer, &text);
                    let _ = win32.memory.write_u8(buffer + text.len() as u64, 0);
                    text.len() as u64
                }
            } else if options & 0x2 != 0 {
                write_result_buffer(win32, buffer, count, &text, false)
            } else {
                write_result_buffer(win32, buffer, count, &text, true)
            }
        }
        "stdio_common_vfprintf" => {
            let stream = arg(args, 1);
            let fmt = read_c_bytes(win32, arg(args, 2), MAX_STRING);
            let mut cursor = VaCursor::for_va_list(win32, arg(args, 4));
            let text = format(win32, &fmt, &mut cursor, false);
            win32.crt_stream_write(stream, &text).max(0) as u64
        }
        "stdio_common_vswprintf" | "stdio_common_vswprintf_s" | "stdio_common_vsnwprintf_s" => {
            let buffer = arg(args, 1);
            let count = arg(args, 2);
            let fmt = wide_format_text(win32, arg(args, 3));
            let mut cursor = VaCursor::for_va_list(win32, arg(args, 5));
            let text = format(win32, &fmt, &mut cursor, true);
            let units = utf8_to_wide(&text);
            if key.ends_with("_s") {
                if buffer == 0 || count == 0 || units.len() as u64 >= count {
                    if buffer != 0 && count > 0 {
                        let _ = win32.memory.write(buffer, &vec![0u8; (count as usize * 2).min(1 << 16)]);
                    }
                    return Some((-1i32) as u32 as u64);
                }
                for (index, unit) in units.iter().enumerate() {
                    let _ = win32.memory.write_u16(buffer + index as u64 * 2, *unit);
                }
                let _ = win32.memory.write_u16(buffer + units.len() as u64 * 2, 0);
                units.len() as u64
            } else if count == u64::MAX {
                if buffer == 0 {
                    (-1i32) as u32 as u64
                } else {
                    for (index, unit) in units.iter().enumerate() {
                        let _ = win32.memory.write_u16(buffer + index as u64 * 2, *unit);
                    }
                    let _ = win32.memory.write_u16(buffer + units.len() as u64 * 2, 0);
                    units.len() as u64
                }
            } else if count == 0 {
                units.len() as u64
            } else {
                let written = units.len().min(count as usize - 1);
                for (index, unit) in units[..written].iter().enumerate() {
                    let _ = win32.memory.write_u16(buffer + index as u64 * 2, *unit);
                }
                let _ = win32.memory.write_u16(buffer + written as u64 * 2, 0);
                if units.len() as u64 >= count {
                    (-1i32) as u32 as u64
                } else {
                    units.len() as u64
                }
            }
        }
        "stdio_common_vfwprintf" => {
            let stream = arg(args, 1);
            let fmt = wide_format_text(win32, arg(args, 2));
            let mut cursor = VaCursor::for_va_list(win32, arg(args, 4));
            let text = format(win32, &fmt, &mut cursor, true);
            win32.crt_stream_write(stream, &text).max(0) as u64
        }
        "wprintf" => {
            let fmt = wide_format_text(win32, arg(args, 0));
            let mut cursor = VaCursor::for_call(win32, args, 1);
            let text = format(win32, &fmt, &mut cursor, true);
            let stream = win32.crt_std_stream(1);
            win32.crt_stream_write(stream, &text).max(0) as u64
        }
        "fwprintf" => {
            let stream = arg(args, 0);
            let fmt = wide_format_text(win32, arg(args, 1));
            let mut cursor = VaCursor::for_call(win32, args, 2);
            let text = format(win32, &fmt, &mut cursor, true);
            win32.crt_stream_write(stream, &text).max(0) as u64
        }
        // ------------------------------------------------------------------
        // scanf family
        // ------------------------------------------------------------------
        "sscanf" | "vsscanf" => {
            let source = arg(args, 0);
            let mut bytes = Vec::new();
            for index in 0..MAX_STRING as u64 {
                match win32.memory.read_u8(source + index) {
                    Ok(0) | Err(_) => break,
                    Ok(byte) => bytes.push(byte),
                }
            }
            let fmt = read_c_bytes(win32, arg(args, 1), MAX_STRING);
            let mut input = SliceInput { bytes, position: 0 };
            let mut cursor = if key == "sscanf" {
                VaCursor::for_call(win32, args, 2)
            } else {
                VaCursor::for_va_list(win32, arg(args, 2))
            };
            let result = scan_format(win32, &mut input, &fmt, &mut cursor);
            result as i64 as u64
        }
        "stdio_common_vsscanf" => {
            let source = arg(args, 1);
            let length = arg(args, 2);
            let limit = if length == u64::MAX { MAX_STRING } else { (length as usize).min(MAX_STRING) };
            let mut bytes = Vec::new();
            for index in 0..limit as u64 {
                match win32.memory.read_u8(source + index) {
                    Ok(0) | Err(_) => break,
                    Ok(byte) => bytes.push(byte),
                }
            }
            let fmt = read_c_bytes(win32, arg(args, 3), MAX_STRING);
            let mut input = SliceInput { bytes, position: 0 };
            let mut cursor = VaCursor::for_va_list(win32, arg(args, 5));
            scan_format(win32, &mut input, &fmt, &mut cursor) as i64 as u64
        }
        "scanf" | "fscanf" | "vscanf" | "vfscanf" => {
            let (stream, fmt_index, mut cursor) = match key {
                "scanf" => (win32.crt_std_stream(0), 0, VaCursor::for_call(win32, args, 1)),
                "vscanf" => (win32.crt_std_stream(0), 0, VaCursor::for_va_list(win32, arg(args, 1))),
                "fscanf" => (arg(args, 0), 1, VaCursor::for_call(win32, args, 2)),
                _ => (arg(args, 0), 1, VaCursor::for_va_list(win32, arg(args, 2))),
            };
            let fmt = read_c_bytes(win32, arg(args, fmt_index), MAX_STRING);
            let mut input = StreamInput { stream };
            scan_format(win32, &mut input, &fmt, &mut cursor) as i64 as u64
        }
        _ => return None,
    };
    Some(value)
}

fn error_text(code: u32) -> &'static str {
    match code {
        0 => "No error",
        2 => "No such file or directory",
        13 => "Permission denied",
        22 => "Invalid argument",
        34 => "Result too large",
        _ => "Unknown error",
    }
}

#[cfg(test)]
#[allow(clippy::approx_constant, clippy::cast_possible_wrap)]
mod tests {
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

    fn put(win32: &mut Win32, address: u64, bytes: &[u8]) {
        win32.memory.write(address, bytes).unwrap();
    }

    fn put_cstr(win32: &mut Win32, address: u64, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        put(win32, address, &bytes);
    }

    fn get(win32: &Win32, address: u64) -> String {
        win32.memory.read_cstring(address, 4096).unwrap()
    }

    fn render(win32: &mut Win32, fmt: &str, args: &[u64]) -> String {
        let mut cursor = VaCursor::for_call(win32, args, 0);
        String::from_utf8_lossy(&format(win32, fmt.as_bytes(), &mut cursor, false)).into_owned()
    }

    fn render_wide(win32: &mut Win32, fmt: &str, args: &[u64]) -> String {
        let mut cursor = VaCursor::for_call(win32, args, 0);
        let units: Vec<u16> = fmt.encode_utf16().collect();
        let bytes: Vec<u8> = units.iter().map(|unit| *unit as u8).collect();
        String::from_utf8_lossy(&format(win32, &bytes, &mut cursor, true)).into_owned()
    }

    #[test]
    fn integer_conversions_flags_width_precision() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(render(&mut win32, "%d", &[(-42i64) as u64]), "-42");
        assert_eq!(render(&mut win32, "%5d", &[42]), "   42");
        assert_eq!(render(&mut win32, "%-5d|", &[42]), "42   |");
        assert_eq!(render(&mut win32, "%05d", &[42]), "00042");
        assert_eq!(render(&mut win32, "%+d", &[42]), "+42");
        assert_eq!(render(&mut win32, "% d", &[42]), " 42");
        assert_eq!(render(&mut win32, "%x", &[255]), "ff");
        assert_eq!(render(&mut win32, "%X", &[255]), "FF");
        assert_eq!(render(&mut win32, "%#x", &[255]), "0xff");
        assert_eq!(render(&mut win32, "%#X", &[255]), "0XFF");
        assert_eq!(render(&mut win32, "%#o", &[8]), "010");
        assert_eq!(render(&mut win32, "%o", &[8]), "10");
        assert_eq!(render(&mut win32, "%u", &[u64::from(u32::MAX)]), "4294967295");
        assert_eq!(render(&mut win32, "%.3d", &[7]), "007");
        assert_eq!(render(&mut win32, "%.0d", &[0]), "");
        assert_eq!(render(&mut win32, "%8.3d", &[7]), "     007");
        assert_eq!(render(&mut win32, "%08.3d", &[7]), "     007");
        assert_eq!(render(&mut win32, "%lld", &[0x1_0000_0001]), "4294967297");
        assert_eq!(render(&mut win32, "%I64x", &[0xdead_beef]), "deadbeef");
        assert_eq!(render(&mut win32, "%hhd", &[0x1ff]), "-1");
        assert_eq!(render(&mut win32, "%hd", &[0x1_ffff]), "-1");
        assert_eq!(render(&mut win32, "%ld", &[(-5i64) as u64]), "-5");
    }

    #[test]
    fn string_char_and_pointer_conversions() {
        let mut win32 = setup(GuestArch::X64);
        let text = SCRATCH;
        put_cstr(&mut win32, text, "hello");
        assert_eq!(render(&mut win32, "%s", &[text]), "hello");
        assert_eq!(render(&mut win32, "%8s", &[text]), "   hello");
        assert_eq!(render(&mut win32, "%-8s|", &[text]), "hello   |");
        assert_eq!(render(&mut win32, "%.2s", &[text]), "he");
        assert_eq!(render(&mut win32, "%c", &[u64::from(b'Z')]), "Z");
        assert_eq!(render(&mut win32, "%3c", &[u64::from(b'Z')]), "  Z");
        assert_eq!(render(&mut win32, "%p", &[0x1234]), "0000000000001234");
        assert_eq!(render(&mut win32, "%p", &[0]), "0000000000000000");
        assert_eq!(render(&mut win32, "%s", &[0]), "(null)");
    }

    #[test]
    fn pointer_width_follows_the_guest_arch() {
        let mut win32 = setup(GuestArch::X86);
        assert_eq!(render(&mut win32, "%p", &[0x1234]), "00001234");
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(render(&mut win32, "%p", &[0x1234]), "0000000000001234");
    }

    #[test]
    fn float_conversions_are_correctly_rounded() {
        let mut win32 = setup(GuestArch::X64);
        let f = |value: f64| value.to_bits();
        assert_eq!(render(&mut win32, "%f", &[f(1.5)]), "1.500000");
        assert_eq!(render(&mut win32, "%.2f", &[f(3.14159)]), "3.14");
        assert_eq!(render(&mut win32, "%e", &[f(1234.5)]), "1.234500e+03");
        assert_eq!(render(&mut win32, "%.2e", &[f(0.000_123)]), "1.23e-04");
        assert_eq!(render(&mut win32, "%g", &[f(0.0001)]), "0.0001");
        assert_eq!(render(&mut win32, "%g", &[f(100_000.0)]), "100000");
        assert_eq!(render(&mut win32, "%g", &[f(1_000_000.0)]), "1e+06");
        assert_eq!(render(&mut win32, "%g", &[f(123_456_789.0)]), "1.23457e+08");
        assert_eq!(render(&mut win32, "%g", &[f(0.0)]), "0");
        assert_eq!(render(&mut win32, "%#g", &[f(1.5)]), "1.50000");
        assert_eq!(render(&mut win32, "%f", &[f(f64::INFINITY)]), "inf");
        assert_eq!(render(&mut win32, "%f", &[f(f64::NEG_INFINITY)]), "-inf");
        assert_eq!(render(&mut win32, "%F", &[f(f64::INFINITY)]), "INF");
        assert_eq!(render(&mut win32, "%f", &[f(f64::NAN)]), "nan");
        // 2.675 is 2.67499999... in binary: every C library prints 2.67.
        assert_eq!(render(&mut win32, "%.2f", &[f(2.675)]), "2.67");
        // Rounding carries into the exponent.
        assert_eq!(render(&mut win32, "%.3e", &[f(9.9999)]), "1.000e+01");
        assert_eq!(render(&mut win32, "%.3g", &[f(9.9999)]), "10");
        assert_eq!(render(&mut win32, "%08.2f", &[f(3.14159)]), "00003.14");
        assert_eq!(render(&mut win32, "%+f", &[f(1.0)]), "+1.000000");
        assert_eq!(render(&mut win32, "% f", &[f(1.0)]), " 1.000000");
        assert_eq!(render(&mut win32, "%a", &[f(1.0)]), "0x1.0p+0");
        assert_eq!(render(&mut win32, "%a", &[f(0.5)]), "0x1.0p-1");
        assert_eq!(render(&mut win32, "%A", &[f(1.0)]), "0X1.0P+0");
    }

    #[test]
    fn star_width_and_precision_consume_arguments() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(render(&mut win32, "%*d", &[5, 42]), "   42");
        assert_eq!(render(&mut win32, "%-*d", &[5, 42]), "42   ");
        assert_eq!(
            render(&mut win32, "%.*f", &[2, 3.14159f64.to_bits()]),
            "3.14"
        );
    }

    #[test]
    fn xmm_registers_supply_float_arguments_on_x64() {
        let mut win32 = setup(GuestArch::X64);
        // Slot holds garbage; XMM0 holds the real value.
        win32.set_crt_xmm([u128::from(1.25f64.to_bits()), 0, 0, 0]);
        assert_eq!(render(&mut win32, "%f", &[0xdead_beef]), "1.250000");
    }

    #[test]
    fn mixed_integer_and_float_arguments_advance_independently() {
        let mut win32 = setup(GuestArch::X64);
        win32.set_crt_xmm([u128::from(1.25f64.to_bits()), 0, 0, 0]);
        // Slots: [7][float slot][9]; the float comes from XMM0.
        assert_eq!(
            render(&mut win32, "%d %f %d", &[7, 0xdead_beef, 9]),
            "7 1.250000 9"
        );
    }

    #[test]
    fn x86_double_arguments_span_two_slots() {
        let mut win32 = setup(GuestArch::X86);
        let bits = 1.5f64.to_bits();
        let low = bits & 0xffff_ffff;
        let high = bits >> 32;
        assert_eq!(render(&mut win32, "%f %d", &[low, high, 7]), "1.500000 7");
    }

    #[test]
    fn percent_n_writes_the_count_at_the_requested_width() {
        let mut win32 = setup(GuestArch::X64);
        let out = SCRATCH;
        render(&mut win32, "abc%n", &[out]);
        assert_eq!(win32.memory.read_u32(out).unwrap(), 3);
        let wide_out = SCRATCH + 0x10;
        render(&mut win32, "abcdef%lln", &[wide_out]);
        assert_eq!(win32.memory.read_u64(wide_out).unwrap(), 6);

        let mut win32 = setup(GuestArch::X86);
        let out = SCRATCH;
        render(&mut win32, "xy%n", &[out]);
        assert_eq!(win32.memory.read_u32(out).unwrap(), 2);
    }

    #[test]
    fn sprintf_and_snprintf_dispatch() {
        let mut win32 = setup(GuestArch::X64);
        let buffer = SCRATCH + 0x800;
        let fmt = SCRATCH;
        put_cstr(&mut win32, fmt, "%d-%s");
        let text = SCRATCH + 0x100;
        put_cstr(&mut win32, text, "ok");
        let written = win32
            .dispatch("msvcrt.dll", "sprintf", &[buffer, fmt, 7, text])
            .unwrap();
        assert_eq!(written, 4);
        assert_eq!(get(&win32, buffer), "7-ok");

        // C99 snprintf: returns the full length, truncates and terminates.
        let written = win32
            .dispatch("msvcrt.dll", "snprintf", &[buffer, 3, fmt, 7, text])
            .unwrap();
        assert_eq!(written, 4);
        assert_eq!(get(&win32, buffer), "7-");

        // Legacy _snprintf: returns -1 and does not terminate.
        let written = win32
            .dispatch("msvcrt.dll", "_snprintf", &[buffer, 3, fmt, 7, text])
            .unwrap();
        assert_eq!(written as u32, u32::MAX);
    }

    #[test]
    fn stdio_common_vsprintf_reads_a_guest_va_list() {
        let mut win32 = setup(GuestArch::X64);
        let buffer = SCRATCH + 0x800;
        let fmt = SCRATCH;
        put_cstr(&mut win32, fmt, "%d/%x");
        let text = SCRATCH + 0x100;
        put_cstr(&mut win32, text, "va");
        // va_list is a pointer to the argument slot stream on Win64.
        let va = SCRATCH + 0x400;
        for (index, value) in [11u64, 255].iter().enumerate() {
            win32
                .memory
                .write_u64(va + index as u64 * 8, *value)
                .unwrap();
        }
        let written = win32
            .dispatch(
                "api-ms-win-crt-stdio-l1-1-0.dll",
                "__stdio_common_vsprintf",
                &[0x1, buffer, u64::MAX, fmt, 0, va],
            )
            .unwrap();
        assert_eq!(written, 5);
        assert_eq!(get(&win32, buffer), "11/ff");
    }

    #[test]
    fn sscanf_parses_integers_strings_and_floats() {
        let mut win32 = setup(GuestArch::X64);
        let input = SCRATCH;
        put_cstr(&mut win32, input, "  42 -17 ff hello 3.5");
        let fmt = SCRATCH + 0x100;
        put_cstr(&mut win32, fmt, "%d %d %x %s %f");
        let out = SCRATCH + 0x200;
        let string_out = SCRATCH + 0x300;
        let assigned = win32
            .dispatch(
                "msvcrt.dll",
                "sscanf",
                &[input, fmt, out, out + 4, out + 8, string_out, out + 0x10],
            )
            .unwrap();
        assert_eq!(assigned, 5);
        assert_eq!(win32.memory.read_u32(out).unwrap() as i32, 42);
        assert_eq!(win32.memory.read_u32(out + 4).unwrap() as i32, -17);
        assert_eq!(win32.memory.read_u32(out + 8).unwrap(), 0xff);
        assert_eq!(get(&win32, string_out), "hello");
        assert_eq!(
            f32::from_bits(win32.memory.read_u32(out + 0x10).unwrap()),
            3.5
        );
    }

    #[test]
    fn sscanf_width_scanset_and_percent_n() {
        let mut win32 = setup(GuestArch::X64);
        let input = SCRATCH;
        put_cstr(&mut win32, input, "123abcXYZ");
        let fmt = SCRATCH + 0x100;
        put_cstr(&mut win32, fmt, "%3d%[a-z]%n");
        let out = SCRATCH + 0x200;
        let set_out = SCRATCH + 0x300;
        let assigned = win32
            .dispatch("msvcrt.dll", "sscanf", &[input, fmt, out, set_out, out + 8])
            .unwrap();
        assert_eq!(assigned, 2);
        assert_eq!(win32.memory.read_u32(out).unwrap(), 123);
        assert_eq!(get(&win32, set_out), "abc");
        assert_eq!(win32.memory.read_u32(out + 8).unwrap(), 6);
    }

    #[test]
    fn sscanf_returns_eof_on_immediate_input_failure() {
        let mut win32 = setup(GuestArch::X64);
        let input = SCRATCH;
        put_cstr(&mut win32, input, "");
        let fmt = SCRATCH + 0x100;
        put_cstr(&mut win32, fmt, "%d");
        let out = SCRATCH + 0x200;
        let result = win32
            .dispatch("msvcrt.dll", "sscanf", &[input, fmt, out])
            .unwrap();
        assert_eq!(result as u32 as i32, -1);
    }

    #[test]
    fn wide_formatting_uses_wide_string_arguments() {
        let mut win32 = setup(GuestArch::X64);
        let wide = SCRATCH;
        let units: Vec<u16> = "wide".encode_utf16().chain([0]).collect();
        for (index, unit) in units.iter().enumerate() {
            win32.memory.write_u16(wide + index as u64 * 2, *unit).unwrap();
        }
        assert_eq!(render_wide(&mut win32, "%s", &[wide]), "wide");
        let narrow = SCRATCH + 0x100;
        put_cstr(&mut win32, narrow, "narrow");
        assert_eq!(render_wide(&mut win32, "%hs", &[narrow]), "narrow");
    }
}
