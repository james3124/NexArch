//! Minimal GDI32 device-context and bitmap model.
//!
//! Device contexts and GDI objects live in guest-visible tables. Bitmaps
//! keep their pixels in guest memory, so `CreateDIBSection` hands the guest
//! a real buffer and `BitBlt` copies it.

use std::collections::BTreeMap;

use nexarch_common::{GuestArch, GuestMemory, Protect};

use crate::api::Win32;

/// GDI32 module name.
pub const GDI32_MODULE: &str = "gdi32.dll";

/// `SRCCOPY` raster operation.
pub const SRCCOPY: u32 = 0x00CC_0020;

/// Built-in 8x8 bitmap font for printable ASCII (`0x20..=0x7E`).
///
/// Each entry is one glyph, one byte per row, top row first. Within a row
/// bit 7 is the leftmost pixel and bit 0 the rightmost.
pub const FONT_8X8: [[u8; 8]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // ' '
    [0x10, 0x10, 0x10, 0x10, 0x10, 0x00, 0x10, 0x00], // '!'
    [0x24, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // '"'
    [0x24, 0x24, 0x7E, 0x24, 0x7E, 0x24, 0x24, 0x00], // '#'
    [0x10, 0x3E, 0x50, 0x38, 0x14, 0x7C, 0x10, 0x00], // '$'
    [0xC8, 0xD0, 0x20, 0x40, 0x80, 0xB0, 0x30, 0x00], // '%'
    [0x60, 0x90, 0xA0, 0x40, 0xA8, 0x90, 0x68, 0x00], // '&'
    [0x20, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // '\''
    [0x10, 0x20, 0x40, 0x40, 0x40, 0x20, 0x10, 0x00], // '('
    [0x40, 0x20, 0x10, 0x10, 0x10, 0x20, 0x40, 0x00], // ')'
    [0x00, 0x20, 0xA8, 0x70, 0xA8, 0x20, 0x00, 0x00], // '*'
    [0x00, 0x20, 0x20, 0xF8, 0x20, 0x20, 0x00, 0x00], // '+'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x20, 0x40], // ','
    [0x00, 0x00, 0x00, 0xF8, 0x00, 0x00, 0x00, 0x00], // '-'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x60, 0x60, 0x00], // '.'
    [0x08, 0x08, 0x10, 0x10, 0x20, 0x40, 0x40, 0x80], // '/'
    [0x78, 0x84, 0x8C, 0x94, 0xC4, 0x84, 0x78, 0x00], // '0'
    [0x20, 0x60, 0x20, 0x20, 0x20, 0x20, 0x70, 0x00], // '1'
    [0x78, 0x84, 0x04, 0x08, 0x30, 0x40, 0xFC, 0x00], // '2'
    [0xFC, 0x04, 0x08, 0x18, 0x04, 0x84, 0x78, 0x00], // '3'
    [0x08, 0x18, 0x28, 0x48, 0xFC, 0x08, 0x08, 0x00], // '4'
    [0xFC, 0x80, 0xF8, 0x04, 0x04, 0x84, 0x78, 0x00], // '5'
    [0x38, 0x40, 0x80, 0xF8, 0x84, 0x84, 0x78, 0x00], // '6'
    [0xFC, 0x04, 0x08, 0x10, 0x20, 0x20, 0x20, 0x00], // '7'
    [0x78, 0x84, 0x84, 0x78, 0x84, 0x84, 0x78, 0x00], // '8'
    [0x78, 0x84, 0x84, 0x7C, 0x04, 0x08, 0x70, 0x00], // '9'
    [0x00, 0x60, 0x60, 0x00, 0x60, 0x60, 0x00, 0x00], // ':'
    [0x00, 0x60, 0x60, 0x00, 0x60, 0x60, 0x40, 0x00], // ';'
    [0x00, 0x10, 0x20, 0x40, 0x20, 0x10, 0x00, 0x00], // '<'
    [0x00, 0x00, 0xF8, 0x00, 0xF8, 0x00, 0x00, 0x00], // '='
    [0x00, 0x40, 0x20, 0x10, 0x20, 0x40, 0x00, 0x00], // '>'
    [0x70, 0x88, 0x08, 0x10, 0x20, 0x00, 0x20, 0x00], // '?'
    [0x78, 0x84, 0xB4, 0xA4, 0xB4, 0x80, 0x70, 0x00], // '@'
    [0x20, 0x50, 0x88, 0x88, 0xF8, 0x88, 0x88, 0x00], // 'A'
    [0xF0, 0x88, 0x88, 0xF0, 0x88, 0x88, 0xF0, 0x00], // 'B'
    [0x70, 0x88, 0x80, 0x80, 0x80, 0x88, 0x70, 0x00], // 'C'
    [0xE0, 0x90, 0x88, 0x88, 0x88, 0x90, 0xE0, 0x00], // 'D'
    [0xF8, 0x80, 0x80, 0xF0, 0x80, 0x80, 0xF8, 0x00], // 'E'
    [0xF8, 0x80, 0x80, 0xF0, 0x80, 0x80, 0x80, 0x00], // 'F'
    [0x70, 0x88, 0x80, 0x98, 0x88, 0x88, 0x70, 0x00], // 'G'
    [0x88, 0x88, 0x88, 0xF8, 0x88, 0x88, 0x88, 0x00], // 'H'
    [0xE0, 0x40, 0x40, 0x40, 0x40, 0x40, 0xE0, 0x00], // 'I'
    [0x38, 0x10, 0x10, 0x10, 0x10, 0x90, 0x60, 0x00], // 'J'
    [0x88, 0x90, 0xA0, 0xC0, 0xA0, 0x90, 0x88, 0x00], // 'K'
    [0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0xF8, 0x00], // 'L'
    [0x88, 0xD8, 0xA8, 0xA8, 0x88, 0x88, 0x88, 0x00], // 'M'
    [0x88, 0xC8, 0xA8, 0xA8, 0x98, 0x88, 0x88, 0x00], // 'N'
    [0x70, 0x88, 0x88, 0x88, 0x88, 0x88, 0x70, 0x00], // 'O'
    [0xF0, 0x88, 0x88, 0xF0, 0x80, 0x80, 0x80, 0x00], // 'P'
    [0x70, 0x88, 0x88, 0x88, 0xA8, 0x90, 0x68, 0x00], // 'Q'
    [0xF0, 0x88, 0x88, 0xF0, 0xA0, 0x90, 0x88, 0x00], // 'R'
    [0x78, 0x80, 0x80, 0x70, 0x08, 0x88, 0x70, 0x00], // 'S'
    [0xF8, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x00], // 'T'
    [0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x70, 0x00], // 'U'
    [0x88, 0x88, 0x88, 0x88, 0x50, 0x50, 0x20, 0x00], // 'V'
    [0x88, 0x88, 0x88, 0xA8, 0xA8, 0xD8, 0x88, 0x00], // 'W'
    [0x88, 0x50, 0x20, 0x20, 0x20, 0x50, 0x88, 0x00], // 'X'
    [0x88, 0x50, 0x20, 0x20, 0x20, 0x20, 0x20, 0x00], // 'Y'
    [0xF8, 0x08, 0x10, 0x20, 0x40, 0x80, 0xF8, 0x00], // 'Z'
    [0x70, 0x40, 0x40, 0x40, 0x40, 0x40, 0x70, 0x00], // '['
    [0x80, 0x40, 0x40, 0x20, 0x10, 0x10, 0x08, 0x00], // '\\'
    [0xE0, 0x20, 0x20, 0x20, 0x20, 0x20, 0xE0, 0x00], // ']'
    [0x20, 0x50, 0x88, 0x00, 0x00, 0x00, 0x00, 0x00], // '^'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF], // '_'
    [0x40, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // '`'
    [0x00, 0x00, 0x70, 0x08, 0x78, 0x88, 0x78, 0x00], // 'a'
    [0x80, 0x80, 0xF0, 0x88, 0x88, 0x88, 0xF0, 0x00], // 'b'
    [0x00, 0x00, 0x70, 0x80, 0x80, 0x88, 0x70, 0x00], // 'c'
    [0x08, 0x08, 0x78, 0x88, 0x88, 0x88, 0x78, 0x00], // 'd'
    [0x00, 0x00, 0x70, 0x88, 0xF8, 0x80, 0x70, 0x00], // 'e'
    [0x30, 0x40, 0xF0, 0x40, 0x40, 0x40, 0x40, 0x00], // 'f'
    [0x00, 0x00, 0x78, 0x88, 0x88, 0x78, 0x08, 0x70], // 'g'
    [0x80, 0x80, 0xF0, 0x88, 0x88, 0x88, 0x88, 0x00], // 'h'
    [0x20, 0x00, 0x60, 0x20, 0x20, 0x20, 0x70, 0x00], // 'i'
    [0x10, 0x00, 0x30, 0x10, 0x10, 0x10, 0x90, 0x60], // 'j'
    [0x80, 0x80, 0x90, 0xA0, 0xC0, 0xA0, 0x90, 0x00], // 'k'
    [0x60, 0x20, 0x20, 0x20, 0x20, 0x20, 0x70, 0x00], // 'l'
    [0x00, 0x00, 0xD0, 0xA8, 0xA8, 0xA8, 0xA8, 0x00], // 'm'
    [0x00, 0x00, 0xF0, 0x88, 0x88, 0x88, 0x88, 0x00], // 'n'
    [0x00, 0x00, 0x70, 0x88, 0x88, 0x88, 0x70, 0x00], // 'o'
    [0x00, 0x00, 0xF0, 0x88, 0x88, 0xF0, 0x80, 0x80], // 'p'
    [0x00, 0x00, 0x78, 0x88, 0x88, 0x78, 0x08, 0x08], // 'q'
    [0x00, 0x00, 0xB0, 0xC0, 0x80, 0x80, 0x80, 0x00], // 'r'
    [0x00, 0x00, 0x78, 0x80, 0x70, 0x08, 0xF0, 0x00], // 's'
    [0x40, 0x40, 0xF0, 0x40, 0x40, 0x48, 0x30, 0x00], // 't'
    [0x00, 0x00, 0x88, 0x88, 0x88, 0x88, 0x78, 0x00], // 'u'
    [0x00, 0x00, 0x88, 0x88, 0x88, 0x50, 0x20, 0x00], // 'v'
    [0x00, 0x00, 0x88, 0x88, 0xA8, 0xA8, 0x50, 0x00], // 'w'
    [0x00, 0x00, 0x88, 0x50, 0x20, 0x50, 0x88, 0x00], // 'x'
    [0x00, 0x00, 0x88, 0x88, 0x88, 0x78, 0x08, 0x70], // 'y'
    [0x00, 0x00, 0xF8, 0x10, 0x20, 0x40, 0xF8, 0x00], // 'z'
    [0x10, 0x20, 0x20, 0x40, 0x20, 0x20, 0x10, 0x00], // '{'
    [0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x00], // '|'
    [0x40, 0x20, 0x20, 0x10, 0x20, 0x20, 0x40, 0x00], // '}'
    [0x00, 0x00, 0x48, 0xA8, 0x90, 0x00, 0x00, 0x00], // '~'
];

/// One GDI object or device context.
#[derive(Clone, Debug)]
pub enum GdiObject {
    /// Device context with its selected objects and text state.
    Dc {
        /// Selected bitmap handle.
        bitmap: u64,
        /// Selected brush handle.
        brush: u64,
        /// Selected pen handle.
        pen: u64,
        /// Selected font handle.
        font: u64,
        /// Background mode.
        bk_mode: u32,
        /// Text colour (`COLORREF`).
        text_color: u32,
        /// Background colour (`COLORREF`).
        bk_color: u32,
        /// Clipping region handle (0 = no clip).
        clip: u64,
    },
    /// 32-bit-per-pixel bitmap backed by guest memory.
    Bitmap {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Guest address of the pixel buffer (`width * height * 4` bytes).
        bits: u64,
    },
    /// Solid brush or pen (colour only).
    Brush {
        /// `COLORREF`.
        color: u32,
    },
    /// Font object.
    Font,
    /// Rectangular region (`None` is the empty region).
    Region {
        /// `(left, top, right, bottom)`.
        rect: Option<(i32, i32, i32, i32)>,
    },
}

/// GDI state: handle table plus display gamma ramp.
#[derive(Debug)]
pub struct Gdi32 {
    objects: BTreeMap<u64, GdiObject>,
    next: u64,
    /// 3 x 256 entries (red, green, blue) of 16-bit gamma values.
    gamma: [u16; 768],
}

impl Default for Gdi32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Gdi32 {
    /// Create an empty GDI object table.
    #[must_use]
    pub fn new() -> Self {
        let mut gamma = [0u16; 768];
        for i in 0..256usize {
            let value = (i as u16) << 8;
            gamma[i] = value;
            gamma[256 + i] = value;
            gamma[512 + i] = value;
        }
        Self {
            objects: BTreeMap::new(),
            next: 0x0100_0000,
            gamma,
        }
    }

    /// Number of live objects.
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Look up an object.
    #[must_use]
    pub fn get(&self, handle: u64) -> Option<&GdiObject> {
        self.objects.get(&handle)
    }

    fn insert(&mut self, object: GdiObject) -> u64 {
        let handle = self.next;
        self.next += 4;
        self.objects.insert(handle, object);
        handle
    }

    /// Replace the rectangle of a region object.
    pub fn set_region_rect(&mut self, handle: u64, rect: Option<(i32, i32, i32, i32)>) -> bool {
        if let Some(GdiObject::Region { rect: dest }) = self.objects.get_mut(&handle) {
            *dest = rect;
            true
        } else {
            false
        }
    }
}

fn create_dc(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.gdi.insert(GdiObject::Dc {
        bitmap: 0,
        brush: 0,
        pen: 0,
        font: 0,
        bk_mode: 2,    // OPAQUE
        text_color: 0, // black
        bk_color: 0x00FF_FFFF,
        clip: 0,
    })
}

/// `CreateDCW(driver, device, port, devmode)`: a display DC with no
/// selected bitmap (only capabilities are queried on it in practice).
fn create_dc_w(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.gdi.insert(GdiObject::Dc {
        bitmap: 0,
        brush: 0,
        pen: 0,
        font: 0,
        bk_mode: 2,
        text_color: 0,
        bk_color: 0x00FF_FFFF,
        clip: 0,
    })
}

/// Validated 32-bpp bitmap byte size (HIGH-1): guest dimensions are
/// i32s; a negative height (top-down DIB) must not become a huge
/// unsigned, and total size is capped well below host-abort territory.
fn bitmap_size(width: i32, height: i32) -> Option<(u32, u32, u64)> {
    if width <= 0 || width > 32_768 || height == 0 || height.unsigned_abs() > 32_768 {
        return None;
    }
    let height = height.unsigned_abs();
    let size = u64::from(width as u32)
        .checked_mul(u64::from(height))?
        .checked_mul(4)?;
    if size > (256 << 20) {
        return None;
    }
    Some((width as u32, height, size.max(4)))
}

fn create_compatible_bitmap(win32: &mut Win32, args: &[u64]) -> u64 {
    let width = args.get(1).copied().unwrap_or(0) as u32 as i32;
    let height = args.get(2).copied().unwrap_or(0) as u32 as i32;
    let Some((width, height, size)) = bitmap_size(width, height) else {
        return 0;
    };
    let bits = win32
        .memory
        .allocate(size, Protect::ReadWrite)
        .unwrap_or(0);
    win32.gdi.insert(GdiObject::Bitmap {
        width,
        height,
        bits,
    })
}

fn create_dib_section(win32: &mut Win32, args: &[u64]) -> u64 {
    // BITMAPINFO at args[1]: biWidth at +4, biHeight at +8 (i32).
    let info = args.get(1).copied().unwrap_or(0);
    let bits_out = args.get(3).copied().unwrap_or(0);
    let (raw_width, raw_height) = if info != 0 {
        (
            win32.memory.read_u32(info + 4).unwrap_or(0) as i32,
            win32.memory.read_u32(info + 8).unwrap_or(0) as i32,
        )
    } else {
        (1, 1)
    };
    let Some((width, height, size)) = bitmap_size(raw_width, raw_height) else {
        return 0;
    };
    let bits = win32.memory.allocate(size, Protect::ReadWrite).unwrap_or(0);
    if bits_out != 0 {
        if win32.arch() == GuestArch::X64 {
            let _ = win32.memory.write_u64(bits_out, bits);
        } else {
            let _ = win32.memory.write_u32(bits_out, bits as u32);
        }
    }
    win32.gdi.insert(GdiObject::Bitmap {
        width,
        height,
        bits,
    })
}

/// `FillRect`: fill a RECT in the DC's selected bitmap with the brush colour.
fn fill_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let rect = args.get(1).copied().unwrap_or(0);
    let brush = args.get(2).copied().unwrap_or(0);
    if rect == 0 {
        return 0;
    }
    let color = match win32.gdi.objects.get(&brush) {
        Some(GdiObject::Brush { color }) => *color,
        _ => 0,
    };
    // COLORREF 0x00BBGGRR -> 0xAARRGGBB.
    let pixel = 0xff00_0000
        | (u32::from((color & 0xff) as u8) << 16)
        | (((color >> 8) & 0xff) << 8)
        | ((color >> 16) & 0xff);
    let bitmap = match win32.gdi.objects.get(&dc) {
        Some(GdiObject::Dc { bitmap, .. }) => *bitmap,
        _ => 0,
    };
    let (width, height, bits) = match win32.gdi.objects.get(&bitmap) {
        Some(GdiObject::Bitmap {
            width,
            height,
            bits,
        }) => (*width, *height, *bits),
        _ => return 0,
    };
    let left = low_i32(u64::from(win32.memory.read_u32(rect).unwrap_or(0)));
    let top = low_i32(u64::from(win32.memory.read_u32(rect + 4).unwrap_or(0)));
    let right = low_i32(u64::from(win32.memory.read_u32(rect + 8).unwrap_or(0)));
    let bottom = low_i32(u64::from(win32.memory.read_u32(rect + 12).unwrap_or(0)));
    for y in top.max(0)..bottom.min(low_i32(u64::from(height))) {
        for x in left.max(0)..right.min(low_i32(u64::from(width))) {
            let at = bits + (y as u64 * u64::from(width) + x as u64) * 4;
            let _ = win32.memory.write_u32(at, pixel);
        }
    }
    1
}

/// `GetTextExtentPoint32A`: the built-in font is fixed at 8x8.
fn get_text_extent(win32: &mut Win32, args: &[u64]) -> u64 {
    let len = args.get(2).copied().unwrap_or(0);
    let size = args.get(3).copied().unwrap_or(0);
    if size != 0 {
        let _ = win32.memory.write_u32(size, len as u32 * 8);
        let _ = win32.memory.write_u32(size + 4, 8);
    }
    1
}

/// `CreateDIBitmap`: allocate the bitmap from a `BITMAPINFOHEADER` and,
/// with `CBM_INIT`, copy the initial DIB pixels into it.
fn create_dib_bitmap(win32: &mut Win32, args: &[u64]) -> u64 {
    let header = args.get(1).copied().unwrap_or(0);
    let init = args.get(2).copied().unwrap_or(0);
    let bits = args.get(3).copied().unwrap_or(0);
    let info = args.get(4).copied().unwrap_or(0);
    let width = if header != 0 {
        win32.memory.read_u32(header + 4).unwrap_or(0) as i32
    } else {
        0
    };
    let height = if header != 0 {
        win32.memory.read_u32(header + 8).unwrap_or(0) as i32
    } else {
        0
    };
    let Some((width, height, size)) = bitmap_size(width, height) else {
        return 0;
    };
    let data = win32.memory.allocate(size, Protect::ReadWrite).unwrap_or(0);
    let bitmap = win32.gdi.insert(GdiObject::Bitmap {
        width,
        height,
        bits: data,
    });
    if init & 2 != 0 && bits != 0 && info != 0 && height != 0 {
        let _ = dibits(win32, &[0, bitmap, 0, u64::from(height), bits, info], false);
    }
    bitmap
}

fn create_bitmap(win32: &mut Win32, args: &[u64]) -> u64 {
    let width = args.get(1).copied().unwrap_or(0) as u32 as i32;
    let height = args.get(2).copied().unwrap_or(0) as u32 as i32;
    let Some((width, height, size)) = bitmap_size(width, height) else {
        return 0;
    };
    let bits = win32.memory.allocate(size, Protect::ReadWrite).unwrap_or(0);
    win32.gdi.insert(GdiObject::Bitmap {
        width,
        height,
        bits,
    })
}

/// `GetDIBits`/`SetDIBits` for 32-bpp `BITMAPINFO` buffers (`to_guest`
/// selects the direction). Rows are flipped for bottom-up DIBs
/// (`biHeight > 0`).
fn dibits(win32: &mut Win32, args: &[u64], to_guest: bool) -> u64 {
    let bitmap = args.get(1).copied().unwrap_or(0);
    let start = args.get(2).copied().unwrap_or(0) as u32;
    let requested = args.get(3).copied().unwrap_or(0) as u32;
    let bits = args.get(4).copied().unwrap_or(0);
    let info = args.get(5).copied().unwrap_or(0);
    let (width, height, data) = match win32.gdi.objects.get(&bitmap) {
        Some(GdiObject::Bitmap {
            width,
            height,
            bits,
        }) => (*width, *height, *bits),
        _ => return 0,
    };
    if bits == 0 || info == 0 || width == 0 {
        return 0;
    }
    if win32.memory.read_u16(info + 14).unwrap_or(32) != 32 {
        return 0;
    }
    let top_down = low_i32(u64::from(win32.memory.read_u32(info + 8).unwrap_or(0))) < 0;
    let lines = requested.min(height.saturating_sub(start));
    let row_bytes = u64::from(width) * 4;
    for row in 0..lines {
        let image_row = start + row;
        let dib_row = if top_down {
            image_row
        } else {
            height - 1 - image_row
        };
        let image = data + u64::from(image_row) * row_bytes;
        let dib = bits + u64::from(dib_row) * row_bytes;
        let (from, to) = if to_guest { (image, dib) } else { (dib, image) };
        let mut buffer = vec![0u8; row_bytes as usize];
        if win32.memory.read(from, &mut buffer).is_ok() {
            let _ = win32.memory.write(to, &buffer);
        }
    }
    u64::from(lines)
}

/// `StretchBlt`: nearest-neighbour scaling for `SRCCOPY`.
fn stretch_blt(win32: &mut Win32, args: &[u64]) -> u64 {
    let dst_dc = args.first().copied().unwrap_or(0);
    let dx = args.get(1).copied().unwrap_or(0) as i32;
    let dy = args.get(2).copied().unwrap_or(0) as i32;
    let dw = args.get(3).copied().unwrap_or(0) as i32;
    let dh = args.get(4).copied().unwrap_or(0) as i32;
    let src_dc = args.get(5).copied().unwrap_or(0);
    let sx = args.get(6).copied().unwrap_or(0) as i32;
    let sy = args.get(7).copied().unwrap_or(0) as i32;
    let sw = args.get(8).copied().unwrap_or(0) as i32;
    let sh = args.get(9).copied().unwrap_or(0) as i32;
    let rop = args.get(10).copied().unwrap_or(0) as u32;
    if rop != SRCCOPY || dw <= 0 || dh <= 0 || sw <= 0 || sh <= 0 {
        return 1;
    }
    let bitmap_of = |win32: &Win32, dc: u64| match win32.gdi.objects.get(&dc) {
        Some(GdiObject::Dc { bitmap, .. }) => *bitmap,
        _ => 0,
    };
    let dst_bmp = bitmap_of(win32, dst_dc);
    let src_bmp = bitmap_of(win32, src_dc);
    let (dwid, dhei, dptr) = match win32.gdi.objects.get(&dst_bmp) {
        Some(GdiObject::Bitmap { width, height, bits }) => (*width, *height, *bits),
        _ => return 0,
    };
    let (swid, shei, sptr) = match win32.gdi.objects.get(&src_bmp) {
        Some(GdiObject::Bitmap { width, height, bits }) => (*width, *height, *bits),
        _ => return 0,
    };
    for row in 0..dh {
        let target_y = dy + row;
        if target_y < 0 || target_y as u32 >= dhei {
            continue;
        }
        let source_y = sy + (i64::from(row) * i64::from(sh) / i64::from(dh)).max(0) as i32;
        if source_y < 0 || source_y as u32 >= shei {
            continue;
        }
        for col in 0..dw {
            let target_x = dx + col;
            if target_x < 0 || target_x as u32 >= dwid {
                continue;
            }
            let source_x = sx + (i64::from(col) * i64::from(sw) / i64::from(dw)).max(0) as i32;
            if source_x < 0 || source_x as u32 >= swid {
                continue;
            }
            let src = sptr + (source_y as u64 * u64::from(swid) + source_x as u64) * 4;
            let dst = dptr + (target_y as u64 * u64::from(dwid) + target_x as u64) * 4;
            if let Ok(pixel) = win32.memory.read_u32(src) {
                let _ = win32.memory.write_u32(dst, pixel);
            }
        }
    }
    1
}

fn select_object(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let object = args.get(1).copied().unwrap_or(0);
    let kind = match win32.gdi.objects.get(&object) {
        Some(GdiObject::Bitmap { .. }) => 0,
        Some(GdiObject::Brush { .. }) => 1,
        Some(GdiObject::Font) => 2,
        Some(GdiObject::Region { .. } | GdiObject::Dc { .. }) | None => return 0,
    };
    let mut previous = 0;
    if let Some(GdiObject::Dc {
        bitmap,
        brush,
        font,
        ..
    }) = win32.gdi.objects.get_mut(&dc)
    {
        let slot = match kind {
            0 => bitmap,
            1 => brush,
            _ => font,
        };
        previous = *slot;
        *slot = object;
    }
    previous
}

fn delete_object(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = args.first().copied().unwrap_or(0);
    let removed = win32.gdi.objects.remove(&handle);
    // Free the bitmap pixel allocation (HIGH-4): map removal alone
    // leaked the guest buffer per create/delete cycle.
    if let Some(GdiObject::Bitmap { bits, .. }) = removed {
        if bits != 0 {
            let _ = win32.memory.free(bits);
        }
        return 1;
    }
    u64::from(removed.is_some())
}

fn delete_dc(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = args.first().copied().unwrap_or(0);
    u64::from(win32.gdi.objects.remove(&handle).is_some())
}

fn set_bk_mode(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let mode = args.get(1).copied().unwrap_or(0) as u32;
    if let Some(GdiObject::Dc { bk_mode, .. }) = win32.gdi.objects.get_mut(&dc) {
        let previous = *bk_mode;
        *bk_mode = mode;
        return u64::from(previous);
    }
    0
}

fn set_text_color(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let color = args.get(1).copied().unwrap_or(0) as u32;
    if let Some(GdiObject::Dc { text_color, .. }) = win32.gdi.objects.get_mut(&dc) {
        let previous = *text_color;
        *text_color = color;
        return u64::from(previous);
    }
    0
}

fn bitblt(win32: &mut Win32, args: &[u64]) -> u64 {
    let dst_dc = args.first().copied().unwrap_or(0);
    let x = args.get(1).copied().unwrap_or(0) as i32;
    let y = args.get(2).copied().unwrap_or(0) as i32;
    let width = args.get(3).copied().unwrap_or(0) as i32;
    let height = args.get(4).copied().unwrap_or(0) as i32;
    let src_dc = args.get(5).copied().unwrap_or(0);
    let sx = args.get(6).copied().unwrap_or(0) as i32;
    let sy = args.get(7).copied().unwrap_or(0) as i32;
    let rop = args.get(8).copied().unwrap_or(0) as u32;
    if rop != SRCCOPY || width <= 0 || height <= 0 {
        return 1;
    }
    let bitmap_of = |win32: &Win32, dc: u64| match win32.gdi.objects.get(&dc) {
        Some(GdiObject::Dc { bitmap, .. }) => *bitmap,
        _ => 0,
    };
    let dst_bmp = bitmap_of(win32, dst_dc);
    let src_bmp = bitmap_of(win32, src_dc);
    let (dw, dh, dptr) = match win32.gdi.objects.get(&dst_bmp) {
        Some(GdiObject::Bitmap { width, height, bits }) => (*width, *height, *bits),
        _ => return 0,
    };
    let (sw, sh, sptr) = match win32.gdi.objects.get(&src_bmp) {
        Some(GdiObject::Bitmap { width, height, bits }) => (*width, *height, *bits),
        _ => return 0,
    };
    for row in 0..height {
        let dy = y + row;
        let syy = sy + row;
        if dy < 0 || syy < 0 || dy as u32 >= dh || syy as u32 >= sh {
            continue;
        }
        for col in 0..width {
            let dxp = x + col;
            let sxp = sx + col;
            if dxp < 0 || sxp < 0 || dxp as u32 >= dw || sxp as u32 >= sw {
                continue;
            }
            let src = sptr + (syy as u64 * u64::from(sw) + sxp as u64) * 4;
            let dst = dptr + (dy as u64 * u64::from(dw) + dxp as u64) * 4;
            if let Ok(pixel) = win32.memory.read_u32(src) {
                let _ = win32.memory.write_u32(dst, pixel);
            }
        }
    }
    1
}

fn text_out(win32: &mut Win32, args: &[u64], wide: bool) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let x = args.get(1).copied().unwrap_or(0) as i32;
    let y = args.get(2).copied().unwrap_or(0) as i32;
    let text = args.get(3).copied().unwrap_or(0);
    let len = args.get(4).copied().unwrap_or(0);

    let (bitmap, bk_mode, text_color, bk_color) = match win32.gdi.objects.get(&dc) {
        Some(GdiObject::Dc {
            bitmap,
            bk_mode,
            text_color,
            bk_color,
            ..
        }) => (*bitmap, *bk_mode, *text_color, *bk_color),
        _ => return 1,
    };
    let (width, height, bits) = match win32.gdi.objects.get(&bitmap) {
        Some(GdiObject::Bitmap {
            width,
            height,
            bits,
        }) => (*width, *height, *bits),
        _ => return 1,
    };
    if bits == 0 {
        return 1;
    }

    // COLORREF 0x00BBGGRR -> 32-bit pixel 0xAARRGGBB.
    let colorref_to_pixel = |color: u32| {
        let red = color & 0xFF;
        let green = (color >> 8) & 0xFF;
        let blue = (color >> 16) & 0xFF;
        0xFF00_0000 | (red << 16) | (green << 8) | blue
    };
    let color = colorref_to_pixel(text_color);
    let background = colorref_to_pixel(bk_color);
    let opaque = bk_mode == 1;

    let mut pen_x = x;
    for i in 0..len.min(4096) {
        let code = if wide {
            match win32.memory.read_u16(text + i * 2) {
                Ok(code) => code,
                Err(_) => break,
            }
        } else {
            match win32.memory.read_u8(text + i) {
                Ok(code) => u16::from(code),
                Err(_) => break,
            }
        };
        if code == 0 {
            break;
        }
        if (0x20..=0x7E).contains(&code) {
            let glyph = &FONT_8X8[usize::from(code - 0x20)];
            for (row, row_bits) in glyph.iter().enumerate() {
                let py = y + low_i32(row as u64);
                if py < 0 || py as u32 >= height {
                    continue;
                }
                for col in 0..8u32 {
                    let px = pen_x + low_i32(u64::from(col));
                    if px < 0 || px as u32 >= width {
                        continue;
                    }
                    let pixel = if row_bits & (0x80 >> col) != 0 {
                        color
                    } else if opaque {
                        background
                    } else {
                        continue;
                    };
                    let dst = bits + (py as u64 * u64::from(width) + px as u64) * 4;
                    let _ = win32.memory.write_u32(dst, pixel);
                }
            }
        }
        pen_x += 8;
    }
    1
}

fn get_stock_object(win32: &mut Win32, args: &[u64]) -> u64 {
    let index = args.first().copied().unwrap_or(0);
    // Stock objects are stable pseudo handles derived from the index.
    let handle = 0x00F0_0000 + index * 4;
    win32
        .gdi
        .objects
        .entry(handle)
        .or_insert(GdiObject::Brush { color: 0 });
    handle
}

fn create_solid_brush(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.gdi.insert(GdiObject::Brush {
        color: args.first().copied().unwrap_or(0) as u32,
    })
}

fn create_pen(win32: &mut Win32, args: &[u64]) -> u64 {
    win32.gdi.insert(GdiObject::Brush {
        color: args.get(2).copied().unwrap_or(0) as u32,
    })
}

fn create_font(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.gdi.insert(GdiObject::Font)
}

#[allow(clippy::match_same_arms)]
/// `AddFontResourceA/W`: font files are not loaded into the rasterizer's
/// fixed face set, so no fonts are ever added (return 0).
fn add_font_resource(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `RemoveFontResourceA/W`: nothing was added, so removal trivially
/// succeeds.
fn remove_font_resource(_win32: &mut Win32, _args: &[u64]) -> u64 {
    1
}

/// `GetPixel`: DCs carry no retained pixels; report black.
fn get_pixel(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `EnumFontFamiliesExA/W`: the fixed face set enumerates no families.
fn enum_font_families_ex(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// `GetObjectA/W(hObject, cbBuffer, lpBuffer)`: fills BITMAP (32bpp model),
/// LOGBRUSH, or LOGFONTW structures for the modelled object kinds.
fn get_object(win32: &mut Win32, args: &[u64]) -> u64 {
    let handle = arg(args, 0);
    let capacity = arg(args, 1) as usize;
    let buffer = arg(args, 2);
    if buffer == 0 || capacity == 0 {
        return 0;
    }
    let x64 = win32.arch() == GuestArch::X64;
    let mut payload: Vec<u8> = Vec::new();
    match win32.gdi.objects.get(&handle).cloned() {
        Some(GdiObject::Bitmap { width, height, bits }) => {
            payload.resize(if x64 { 32 } else { 24 }, 0);
            payload[4..8].copy_from_slice(&width.to_le_bytes());
            payload[8..12].copy_from_slice(&height.to_le_bytes());
            let width_bytes = width.saturating_mul(4);
            payload[12..16].copy_from_slice(&width_bytes.to_le_bytes());
            payload[16..18].copy_from_slice(&1u16.to_le_bytes());
            payload[18..20].copy_from_slice(&32u16.to_le_bytes());
            if x64 {
                payload[24..32].copy_from_slice(&bits.to_le_bytes());
            } else {
                payload[20..24].copy_from_slice(&(bits as u32).to_le_bytes());
            }
        }
        Some(GdiObject::Brush { color }) => {
            payload.resize(if x64 { 16 } else { 12 }, 0);
            payload[4..8].copy_from_slice(&color.to_le_bytes());
        }
        Some(GdiObject::Font) => {
            // LOGFONTW: the model font carries no metrics or face name.
            payload.resize(92, 0);
        }
        _ => return 0,
    }
    if capacity < payload.len() {
        return 0;
    }
    let _ = win32.memory.write(buffer, &payload);
    payload.len() as u64
}

fn get_device_caps(_win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let index = args.get(1).copied().unwrap_or(0) as u32;
    let _ = dc;
    match index {
        2 => 1,     // TECHNOLOGY: DT_RASDISPLAY
        8 => u64::from(crate::user32::SCREEN_WIDTH as u32), // HORZRES
        10 => u64::from(crate::user32::SCREEN_HEIGHT as u32), // VERTRES
        12 => 32,   // BITSPIXEL
        14 => 1,    // PLANES
        24 => 16_777_216, // NUMCOLORS (true colour)
        38 => 0x0000_0001 | 0x0000_0002 | 0x0000_0004 | 0x0000_0008 | 0x0000_0010
            | 0x0000_0020 | 0x0000_0040 | 0x0000_0080 | 0x0000_0100, // RASTERCAPS: bitblt and friends
        88 => 96,   // LOGPIXELSX
        90 => 96,   // LOGPIXELSY
        116 => 60,  // VREFRESH
        117 => u64::from(crate::user32::SCREEN_HEIGHT as u32), // DESKTOPVERTRES
        118 => u64::from(crate::user32::SCREEN_WIDTH as u32),  // DESKTOPHORZRES
        120 => 0,   // SHADEBLENDCAPS
        121 => 0,   // COLORMGMTCAPS
        _ => 0,
    }
}

/// `GetTextMetricsW`: the built-in 8x8 font metrics.
fn get_text_metrics(win32: &mut Win32, args: &[u64]) -> u64 {
    let metrics = args.get(1).copied().unwrap_or(0);
    if metrics == 0 {
        return 0;
    }
    // TEXTMETRICW (60 bytes): 11 LONGs, 4 WCHARs, then BYTE fields.
    let values: [(u64, u32); 11] = [
        (0, 8),   // tmHeight
        (4, 7),   // tmAscent
        (8, 1),   // tmDescent
        (12, 1),  // tmInternalLeading
        (16, 0),  // tmExternalLeading
        (20, 8),  // tmAveCharWidth
        (24, 8),  // tmMaxCharWidth
        (28, 400), // tmWeight
        (32, 0),  // tmOverhang
        (36, 96), // tmDigitizedAspectX
        (40, 96), // tmDigitizedAspectY
    ];
    for (offset, value) in values {
        let _ = win32.memory.write_u32(metrics + offset, value);
    }
    let _ = win32.memory.write_u16(metrics + 44, 0x20); // tmFirstChar
    let _ = win32.memory.write_u16(metrics + 46, 0x7e); // tmLastChar
    let _ = win32.memory.write_u16(metrics + 48, u16::from(b'?')); // tmDefaultChar
    let _ = win32.memory.write_u16(metrics + 50, u16::from(b' ')); // tmBreakChar
    let _ = win32.memory.write_u8(metrics + 52, 0); // tmItalic
    let _ = win32.memory.write_u8(metrics + 53, 0); // tmUnderlined
    let _ = win32.memory.write_u8(metrics + 54, 0); // tmStruckOut
    let _ = win32.memory.write_u8(metrics + 55, 0); // tmPitchAndFamily
    let _ = win32.memory.write_u8(metrics + 56, 0); // tmCharSet
    1
}

fn create_font_indirect(win32: &mut Win32, _args: &[u64]) -> u64 {
    win32.gdi.insert(GdiObject::Font)
}

/// `ExtTextOutW`: the wide `TextOut` with the rectangle/options ignored.
fn ext_text_out(win32: &mut Win32, args: &[u64]) -> u64 {
    text_out(
        win32,
        &[
            args.first().copied().unwrap_or(0),
            args.get(1).copied().unwrap_or(0),
            args.get(2).copied().unwrap_or(0),
            args.get(5).copied().unwrap_or(0),
            args.get(6).copied().unwrap_or(0),
        ],
        true,
    )
}

/// `Rectangle`: fill with the DC's selected brush (or text colour).
fn rectangle(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let (brush, text_color, bitmap) = match win32.gdi.objects.get(&dc) {
        Some(GdiObject::Dc {
            brush,
            text_color,
            bitmap,
            ..
        }) => (*brush, *text_color, *bitmap),
        _ => return 0,
    };
    let color = match win32.gdi.objects.get(&brush) {
        Some(GdiObject::Brush { color }) => *color,
        _ => text_color,
    };
    let left = args.get(1).copied().unwrap_or(0) as i32;
    let top = args.get(2).copied().unwrap_or(0) as i32;
    let right = args.get(3).copied().unwrap_or(0) as i32;
    let bottom = args.get(4).copied().unwrap_or(0) as i32;
    let (width, height, bits) = match win32.gdi.objects.get(&bitmap) {
        Some(GdiObject::Bitmap {
            width,
            height,
            bits,
        }) => (*width, *height, *bits),
        _ => return 1,
    };
    let pixel = 0xff00_0000
        | (u32::from((color & 0xff) as u8) << 16)
        | (((color >> 8) & 0xff) << 8)
        | ((color >> 16) & 0xff);
    for y in top.max(0)..bottom.min(low_i32(u64::from(height))) {
        for x in left.max(0)..right.min(low_i32(u64::from(width))) {
            let at = bits + (y as u64 * u64::from(width) + x as u64) * 4;
            let _ = win32.memory.write_u32(at, pixel);
        }
    }
    1
}

fn low_i32(value: u64) -> i32 {
    i32::from_ne_bytes((value as u32).to_ne_bytes())
}

fn create_rect_rgn(win32: &mut Win32, args: &[u64]) -> u64 {
    let left = low_i32(args.first().copied().unwrap_or(0));
    let top = low_i32(args.get(1).copied().unwrap_or(0));
    let right = low_i32(args.get(2).copied().unwrap_or(0));
    let bottom = low_i32(args.get(3).copied().unwrap_or(0));
    let rect = if right <= left || bottom <= top {
        None
    } else {
        Some((left, top, right, bottom))
    };
    win32.gdi.insert(GdiObject::Region { rect })
}

#[allow(clippy::match_same_arms)]
fn combine_rgn(win32: &mut Win32, args: &[u64]) -> u64 {
    let dest = args.first().copied().unwrap_or(0);
    let source1 = args.get(1).copied().unwrap_or(0);
    let source2 = args.get(2).copied().unwrap_or(0);
    let mode = args.get(3).copied().unwrap_or(0) as u32;
    let rect_of = |gdi: &Gdi32, handle: u64| match gdi.get(handle) {
        Some(GdiObject::Region { rect }) => Some(*rect),
        _ => None,
    };
    let (Some(first), Some(second)) = (
        rect_of(&win32.gdi, source1),
        rect_of(&win32.gdi, source2),
    ) else {
        return 0;
    };
    let combined = match mode {
        1 => match (first, second) {
            (Some(a), Some(b)) => intersect_rect(a, b),
            _ => None,
        },
        2 => match (first, second) {
            (Some(a), Some(b)) => union_rect(a, b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        },
        // RGN_XOR of overlapping rectangles is a complex region; the
        // union is reported instead (the flat model holds one rectangle).
        3 => match (first, second) {
            (Some(a), Some(b)) => union_rect(a, b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        },
        4 => match (first, second) {
            (Some(a), Some(b)) => difference_rect(a, b),
            (Some(a), None) => Some(a),
            _ => None,
        },
        _ => first,
    };
    if let Some(GdiObject::Region { rect }) = win32.gdi.objects.get_mut(&dest) {
        *rect = combined;
        match combined {
            None => 1,     // NULLREGION
            Some(_) => 2,  // SIMPLEREGION
        }
    } else {
        0
    }
}

fn intersect_rect(
    a: (i32, i32, i32, i32),
    b: (i32, i32, i32, i32),
) -> Option<(i32, i32, i32, i32)> {
    let rect = (a.0.max(b.0), a.1.max(b.1), a.2.min(b.2), a.3.min(b.3));
    if rect.2 <= rect.0 || rect.3 <= rect.1 {
        None
    } else {
        Some(rect)
    }
}

#[allow(clippy::unnecessary_wraps)]
fn union_rect(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    Some((a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
}

fn difference_rect(
    a: (i32, i32, i32, i32),
    b: (i32, i32, i32, i32),
) -> Option<(i32, i32, i32, i32)> {
    // Keep the part of `a` left of `b` (the common window-shaping case).
    if b.0 > a.0 {
        Some((a.0, a.1, b.0.min(a.2), a.3))
    } else {
        None
    }
}

fn get_device_gamma_ramp(win32: &mut Win32, args: &[u64]) -> u64 {
    let ramp = args.get(1).copied().unwrap_or(0);
    if ramp == 0 {
        return 0;
    }
    for (index, value) in win32.gdi.gamma.iter().enumerate() {
        let _ = win32.memory.write_u16(ramp + index as u64 * 2, *value);
    }
    1
}

fn set_device_gamma_ramp(win32: &mut Win32, args: &[u64]) -> u64 {
    let ramp = args.get(1).copied().unwrap_or(0);
    if ramp == 0 {
        return 0;
    }
    for index in 0..768u64 {
        if let Ok(value) = win32.memory.read_u16(ramp + index * 2) {
            win32.gdi.gamma[index as usize] = value;
        }
    }
    1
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

fn create_dc_a(win32: &mut Win32, args: &[u64]) -> u64 {
    create_dc_w(win32, args)
}

fn create_font_indirect_a(win32: &mut Win32, args: &[u64]) -> u64 {
    create_font_indirect(win32, args)
}

/// `ExtTextOutA`: the narrow `TextOut` with the rectangle/options ignored.
fn ext_text_out_a(win32: &mut Win32, args: &[u64]) -> u64 {
    text_out(
        win32,
        &[
            args.first().copied().unwrap_or(0),
            args.get(1).copied().unwrap_or(0),
            args.get(2).copied().unwrap_or(0),
            args.get(5).copied().unwrap_or(0),
            args.get(6).copied().unwrap_or(0),
        ],
        false,
    )
}

/// `GetTextMetricsA`: TEXTMETRICA (CHAR fields instead of WCHAR).
fn get_text_metrics_a(win32: &mut Win32, args: &[u64]) -> u64 {
    let metrics = args.get(1).copied().unwrap_or(0);
    if metrics == 0 {
        return 0;
    }
    let values: [(u64, u32); 11] = [
        (0, 8),
        (4, 7),
        (8, 1),
        (12, 1),
        (16, 0),
        (20, 8),
        (24, 8),
        (28, 400),
        (32, 0),
        (36, 96),
        (40, 96),
    ];
    for (offset, value) in values {
        let _ = win32.memory.write_u32(metrics + offset, value);
    }
    let _ = win32.memory.write_u8(metrics + 44, b' ');
    let _ = win32.memory.write_u8(metrics + 45, b'~');
    let _ = win32.memory.write_u8(metrics + 46, b'?');
    let _ = win32.memory.write_u8(metrics + 47, b' ');
    let _ = win32.memory.write_u8(metrics + 48, 0); // tmItalic
    let _ = win32.memory.write_u8(metrics + 49, 0); // tmUnderlined
    let _ = win32.memory.write_u8(metrics + 50, 0); // tmStruckOut
    let _ = win32.memory.write_u8(metrics + 51, 0); // tmPitchAndFamily
    let _ = win32.memory.write_u8(metrics + 52, 0); // tmCharSet
    1
}

/// Region rectangle and type (`1` empty, `2` simple, `0` not a region).
#[allow(clippy::option_option)]
fn region_rect(gdi: &Gdi32, handle: u64) -> Option<Option<(i32, i32, i32, i32)>> {
    match gdi.get(handle) {
        Some(GdiObject::Region { rect }) => Some(*rect),
        _ => None,
    }
}

fn get_rgn_box(win32: &mut Win32, args: &[u64]) -> u64 {
    let region = args.first().copied().unwrap_or(0);
    let rect = args.get(1).copied().unwrap_or(0);
    match region_rect(&win32.gdi, region) {
        Some(Some(r)) => {
            write_rect(win32, rect, r);
            2
        }
        Some(None) => {
            write_rect(win32, rect, (0, 0, 0, 0));
            1
        }
        None => 0,
    }
}

/// Paint a rectangle into the DC's selected bitmap.
fn paint_rect(
    win32: &mut Win32,
    dc: u64,
    rect: (i32, i32, i32, i32),
    color: u32,
) -> bool {
    let bitmap = match win32.gdi.get(dc) {
        Some(GdiObject::Dc { bitmap, .. }) => *bitmap,
        _ => return false,
    };
    let (width, height, bits) = match win32.gdi.get(bitmap) {
        Some(GdiObject::Bitmap {
            width,
            height,
            bits,
        }) => (*width, *height, *bits),
        _ => return false,
    };
    let pixel = 0xff00_0000
        | (u32::from((color & 0xff) as u8) << 16)
        | (((color >> 8) & 0xff) << 8)
        | ((color >> 16) & 0xff);
    for y in rect.1.max(0)..rect.3.min(low_i32(u64::from(height))) {
        for x in rect.0.max(0)..rect.2.min(low_i32(u64::from(width))) {
            let at = bits + (y as u64 * u64::from(width) + x as u64) * 4;
            let _ = win32.memory.write_u32(at, pixel);
        }
    }
    true
}

fn brush_color(gdi: &Gdi32, brush: u64) -> u32 {
    match gdi.get(brush) {
        Some(GdiObject::Brush { color }) => *color,
        _ => 0,
    }
}

fn fill_rgn(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let region = args.get(1).copied().unwrap_or(0);
    let brush = args.get(2).copied().unwrap_or(0);
    let color = brush_color(&win32.gdi, brush);
    let Some(Some(rect)) = region_rect(&win32.gdi, region) else {
        return 0;
    };
    u64::from(paint_rect(win32, dc, rect, color))
}

fn frame_rgn(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let region = args.get(1).copied().unwrap_or(0);
    let brush = args.get(2).copied().unwrap_or(0);
    let width = args.get(3).copied().unwrap_or(1) as i32;
    let height = args.get(4).copied().unwrap_or(1) as i32;
    let color = brush_color(&win32.gdi, brush);
    let Some(Some((left, top, right, bottom))) = region_rect(&win32.gdi, region) else {
        return 0;
    };
    let mut ok = paint_rect(win32, dc, (left, top, right, top + height), color);
    ok &= paint_rect(win32, dc, (left, bottom - height, right, bottom), color);
    ok &= paint_rect(win32, dc, (left, top, left + width, bottom), color);
    ok &= paint_rect(win32, dc, (right - width, top, right, bottom), color);
    u64::from(ok)
}

fn select_clip_rgn(win32: &mut Win32, args: &[u64]) -> u64 {
    let dc = args.first().copied().unwrap_or(0);
    let region = args.get(1).copied().unwrap_or(0);
    let kind = match region_rect(&win32.gdi, region) {
        Some(Some(_)) => 2,
        Some(None) => 1,
        None => {
            if region != 0 {
                return 0;
            }
            0
        }
    };
    if let Some(GdiObject::Dc { clip, .. }) = win32.gdi.objects.get_mut(&dc) {
        *clip = region;
    }
    kind
}

/// Register the GDI32 exports on `win32` (idempotent).
#[allow(clippy::too_many_lines)]
pub fn register_gdi32_modules(win32: &mut Win32) {
    if win32.proc_address(GDI32_MODULE, "CreateCompatibleDC").is_some() {
        return;
    }
    let exports: &[(&str, crate::api::NativeThunk)] = &[
        ("CreateCompatibleDC", create_dc),
        ("CreateDCW", create_dc_w),
        ("CreateDCA", create_dc_a),
        ("CreateCompatibleBitmap", create_compatible_bitmap),
        ("CreateDIBSection", create_dib_section),
        ("CreateBitmap", create_bitmap),
        ("CreateDIBitmap", create_dib_bitmap),
        ("FillRect", fill_rect),
        ("Rectangle", rectangle),
        ("GetTextExtentPoint32A", get_text_extent),
        ("GetTextExtentPoint32W", get_text_extent),
        ("GetTextMetricsA", get_text_metrics_a),
        ("GetTextMetricsW", get_text_metrics),
        ("ExtTextOutA", ext_text_out_a),
        ("ExtTextOutW", ext_text_out),
        ("GetDIBits", |w, a| dibits(w, a, true)),
        ("SetDIBits", |w, a| dibits(w, a, false)),
        ("StretchBlt", stretch_blt),
        ("SelectObject", select_object),
        ("DeleteObject", delete_object),
        ("DeleteDC", delete_dc),
        ("BitBlt", bitblt),
        ("SetBkMode", set_bk_mode),
        ("SetTextColor", set_text_color),
        ("TextOutA", |w, a| text_out(w, a, false)),
        ("TextOutW", |w, a| text_out(w, a, true)),
        ("GetStockObject", get_stock_object),
        ("CreateSolidBrush", create_solid_brush),
        ("CreatePen", create_pen),
        ("CreateFontA", create_font),
        ("CreateFontW", create_font),
        ("CreateFontIndirectW", create_font_indirect),
        ("CreateFontIndirectA", create_font_indirect_a),
        ("CreateRectRgn", create_rect_rgn),
        ("CombineRgn", combine_rgn),
        ("GetRgnBox", get_rgn_box),
        ("FillRgn", fill_rgn),
        ("FrameRgn", frame_rgn),
        ("SelectClipRgn", select_clip_rgn),
        ("GetDeviceGammaRamp", get_device_gamma_ramp),
        ("SetDeviceGammaRamp", set_device_gamma_ramp),
        ("GetDeviceCaps", get_device_caps),
        ("GetObjectA", get_object),
        ("GetObjectW", get_object),
        ("AddFontResourceA", add_font_resource),
        ("AddFontResourceW", add_font_resource),
        ("RemoveFontResourceA", remove_font_resource),
        ("RemoveFontResourceW", remove_font_resource),
        ("GetPixel", get_pixel),
        ("EnumFontFamiliesExA", enum_font_families_ex),
        ("EnumFontFamiliesExW", enum_font_families_ex),
    ];
    for &(name, thunk) in exports {
        let _ = win32.register_native_export(GDI32_MODULE, name, thunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn dib_section_selection_and_bitblt() {
        let mut w = Win32::new();
        let src_dc = w.dispatch(GDI32_MODULE, "CreateCompatibleDC", &[0]).unwrap();
        let dst_dc = w.dispatch(GDI32_MODULE, "CreateCompatibleDC", &[0]).unwrap();
        assert_ne!(src_dc, 0);
        assert_ne!(dst_dc, 0);

        // 4x2 DIB section, 32 bpp.
        let info = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        w.memory.write_u32(info + 4, 4).unwrap(); // biWidth
        w.memory.write_u32(info + 8, 2).unwrap(); // biHeight
        let bits_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let bitmap = w
            .dispatch(GDI32_MODULE, "CreateDIBSection", &[src_dc, info, 0, bits_out, 0, 0])
            .unwrap();
        assert_ne!(bitmap, 0);
        let bits = w.memory.read_u64(bits_out).unwrap();
        assert_ne!(bits, 0);

        let dst_bitmap = w
            .dispatch(GDI32_MODULE, "CreateCompatibleBitmap", &[dst_dc, 4, 2])
            .unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "SelectObject", &[src_dc, bitmap])
                .unwrap(),
            0
        );
        w.dispatch(GDI32_MODULE, "SelectObject", &[dst_dc, dst_bitmap]);

        // Fill the source with a pattern, blit, and compare.
        for i in 0..8u32 {
            w.memory.write_u32(bits + u64::from(i) * 4, i + 1).unwrap();
        }
        assert_eq!(
            w.dispatch(
                GDI32_MODULE,
                "BitBlt",
                &[dst_dc, 0, 0, 4, 2, src_dc, 0, 0, u64::from(SRCCOPY)]
            )
            .unwrap(),
            1
        );
        let dst_bits = match w.gdi.get(dst_bitmap) {
            Some(GdiObject::Bitmap { bits, .. }) => *bits,
            other => panic!("expected bitmap, got {other:?}"),
        };
        for i in 0..8u32 {
            assert_eq!(w.memory.read_u32(dst_bits + u64::from(i) * 4).unwrap(), i + 1);
        }
        // Mode and colour state round-trip.
        assert_eq!(w.dispatch(GDI32_MODULE, "SetBkMode", &[dst_dc, 1]).unwrap(), 2);
        assert_eq!(w.dispatch(GDI32_MODULE, "SetBkMode", &[dst_dc, 2]).unwrap(), 1);
        assert_eq!(
            w.dispatch(GDI32_MODULE, "SetTextColor", &[dst_dc, 0x00FF_0000])
                .unwrap(),
            0
        );
        // StretchBlt doubles a 2x1 source into a 4x2 destination.
        let src2 = w.dispatch(GDI32_MODULE, "CreateCompatibleDC", &[0]).unwrap();
        let dst2 = w.dispatch(GDI32_MODULE, "CreateCompatibleDC", &[0]).unwrap();
        let src_bmp = w.dispatch(GDI32_MODULE, "CreateBitmap", &[0, 2, 1, 32, 0]).unwrap();
        let dst_bmp = w.dispatch(GDI32_MODULE, "CreateBitmap", &[0, 4, 2, 32, 0]).unwrap();
        w.dispatch(GDI32_MODULE, "SelectObject", &[src2, src_bmp]);
        w.dispatch(GDI32_MODULE, "SelectObject", &[dst2, dst_bmp]);
        let src_bits = match w.gdi.get(src_bmp) {
            Some(GdiObject::Bitmap { bits, .. }) => *bits,
            other => panic!("expected bitmap, got {other:?}"),
        };
        w.memory.write_u32(src_bits, 11).unwrap();
        w.memory.write_u32(src_bits + 4, 22).unwrap();
        assert_eq!(
            w.dispatch(
                GDI32_MODULE,
                "StretchBlt",
                &[dst2, 0, 0, 4, 2, src2, 0, 0, 2, 1, u64::from(SRCCOPY)]
            )
            .unwrap(),
            1
        );
        let dst_bits = match w.gdi.get(dst_bmp) {
            Some(GdiObject::Bitmap { bits, .. }) => *bits,
            other => panic!("expected bitmap, got {other:?}"),
        };
        for row in 0..2u64 {
            assert_eq!(w.memory.read_u32(dst_bits + row * 16).unwrap(), 11);
            assert_eq!(w.memory.read_u32(dst_bits + row * 16 + 8).unwrap(), 22);
        }
        // GetDIBits flips rows for a bottom-up 32-bpp DIB.
        let dib_bmp = w.dispatch(GDI32_MODULE, "CreateBitmap", &[0, 2, 2, 32, 0]).unwrap();
        let dib_bits = match w.gdi.get(dib_bmp) {
            Some(GdiObject::Bitmap { bits, .. }) => *bits,
            other => panic!("expected bitmap, got {other:?}"),
        };
        w.memory.write_u32(dib_bits, 1).unwrap();
        w.memory.write_u32(dib_bits + 4, 2).unwrap();
        w.memory.write_u32(dib_bits + 8, 3).unwrap();
        w.memory.write_u32(dib_bits + 12, 4).unwrap();
        let info = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        w.memory.write_u32(info, 40).unwrap();
        w.memory.write_u32(info + 4, 2).unwrap();
        w.memory.write_u32(info + 8, 2).unwrap();
        w.memory.write_u16(info + 12, 1).unwrap();
        w.memory.write_u16(info + 14, 32).unwrap();
        let out = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "GetDIBits", &[0, dib_bmp, 0, 2, out, info, 0]).unwrap(),
            2
        );
        assert_eq!(w.memory.read_u32(out).unwrap(), 3); // bottom row first
        assert_eq!(w.memory.read_u32(out + 4).unwrap(), 4);
        assert_eq!(w.memory.read_u32(out + 8).unwrap(), 1);
        assert_eq!(w.memory.read_u32(out + 12).unwrap(), 2);

        // FillRect paints the brush colour (COLORREF 0x00FF0000 = blue).
        let fill_dc = w.dispatch(GDI32_MODULE, "CreateCompatibleDC", &[0]).unwrap();
        let fill_bmp = w.dispatch(GDI32_MODULE, "CreateBitmap", &[0, 2, 2, 32, 0]).unwrap();
        w.dispatch(GDI32_MODULE, "SelectObject", &[fill_dc, fill_bmp]);
        let brush = w.dispatch(GDI32_MODULE, "CreateSolidBrush", &[0x00ff_0000]).unwrap();
        let r = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        w.memory.write_u32(r, 0).unwrap();
        w.memory.write_u32(r + 4, 0).unwrap();
        w.memory.write_u32(r + 8, 2).unwrap();
        w.memory.write_u32(r + 12, 1).unwrap();
        assert_eq!(w.dispatch(GDI32_MODULE, "FillRect", &[fill_dc, r, brush]).unwrap(), 1);
        let fill_bits = match w.gdi.get(fill_bmp) {
            Some(GdiObject::Bitmap { bits, .. }) => *bits,
            other => panic!("expected bitmap, got {other:?}"),
        };
        assert_eq!(w.memory.read_u32(fill_bits).unwrap(), 0xff00_00ff);
        assert_eq!(w.memory.read_u32(fill_bits + 4).unwrap(), 0xff00_00ff);
        assert_eq!(w.memory.read_u32(fill_bits + 8).unwrap(), 0);
        let extent = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "GetTextExtentPoint32A", &[fill_dc, 0, 3, extent]).unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(extent).unwrap(), 24);
        assert_eq!(w.memory.read_u32(extent + 4).unwrap(), 8);
        // CreateDIBitmap copies the initial 32-bpp pixels (bottom-up).
        let dib_header = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        w.memory.write_u32(dib_header, 40).unwrap();
        w.memory.write_u32(dib_header + 4, 1).unwrap();
        w.memory.write_u32(dib_header + 8, 2).unwrap();
        w.memory.write_u16(dib_header + 12, 1).unwrap();
        w.memory.write_u16(dib_header + 14, 32).unwrap();
        let dib_pixels = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        w.memory.write_u32(dib_pixels, 7).unwrap(); // bottom row
        w.memory.write_u32(dib_pixels + 4, 9).unwrap(); // top row
        let dib_bitmap = w
            .dispatch(GDI32_MODULE, "CreateDIBitmap", &[0, dib_header, 2, dib_pixels, dib_header, 0])
            .unwrap();
        let dib_data = match w.gdi.get(dib_bitmap) {
            Some(GdiObject::Bitmap { bits, .. }) => *bits,
            other => panic!("expected bitmap, got {other:?}"),
        };
        assert_eq!(w.memory.read_u32(dib_data).unwrap(), 9); // top row first
        assert_eq!(w.memory.read_u32(dib_data + 4).unwrap(), 7);

        assert_eq!(w.dispatch(GDI32_MODULE, "DeleteObject", &[bitmap]).unwrap(), 1);
        assert_eq!(w.dispatch(GDI32_MODULE, "DeleteDC", &[src_dc]).unwrap(), 1);
    }

    #[test]
    fn text_out_rasterises_font() {
        let mut w = Win32::new();
        let dc = w.dispatch(GDI32_MODULE, "CreateCompatibleDC", &[0]).unwrap();
        let bitmap = w
            .dispatch(GDI32_MODULE, "CreateCompatibleBitmap", &[dc, 16, 8])
            .unwrap();
        w.dispatch(GDI32_MODULE, "SelectObject", &[dc, bitmap]);

        // Green text: COLORREF 0x0000FF00 -> pixel 0xFF00FF00.
        let color = 0xFF00_FF00;
        let colorref = 0x0000_FF00;
        w.dispatch(GDI32_MODULE, "SetTextColor", &[dc, colorref]);

        let bits = match w.gdi.get(bitmap) {
            Some(GdiObject::Bitmap { bits, .. }) => *bits,
            other => panic!("expected bitmap, got {other:?}"),
        };
        // Clear the bitmap first so transparent background pixels stay 0.
        for i in 0..16u64 * 8 {
            w.memory.write_u32(bits + i * 4, 0).unwrap();
        }

        let text = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u8(text, b'A').unwrap();
        w.memory.write_u8(text + 1, b'A').unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "TextOutA", &[dc, 0, 0, text, 2])
                .unwrap(),
            1
        );

        let glyph = &FONT_8X8[usize::from(b'A' - 0x20)];
        let pixel = |x: u64, y: u64| w.memory.read_u32(bits + (y * 16 + x) * 4).unwrap();
        for (row, row_bits) in glyph.iter().enumerate() {
            for col in 0..8u64 {
                let expected = if row_bits & (0x80 >> col) != 0 { color } else { 0 };
                assert_eq!(
                    pixel(col, row as u64),
                    expected,
                    "first 'A' at row {row} col {col}"
                );
            }
        }
        // The second character starts exactly 8 pixels to the right.
        for row in 0..8u64 {
            for col in 0..8u64 {
                assert_eq!(
                    pixel(8 + col, row),
                    pixel(col, row),
                    "second 'A' offset at row {row} col {col}"
                );
            }
        }
    }

    #[test]
    fn inert_font_and_pixel_exports() {
        let mut w = Win32::new();
        let dc = w.dispatch(GDI32_MODULE, "CreateCompatibleDC", &[0]).unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "AddFontResourceW", &[0]).unwrap(),
            0
        );
        assert_eq!(
            w.dispatch(GDI32_MODULE, "RemoveFontResourceW", &[0]).unwrap(),
            1
        );
        assert_eq!(w.dispatch(GDI32_MODULE, "GetPixel", &[dc, 1, 1]).unwrap(), 0);
        assert_eq!(
            w.dispatch(GDI32_MODULE, "EnumFontFamiliesExW", &[0, 0, 0])
                .unwrap(),
            0
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn text_metrics_regions_gamma_and_caps() {
        let mut w = Win32::new();
        let dc = w.dispatch(GDI32_MODULE, "CreateCompatibleDC", &[0]).unwrap();
        let metrics = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "GetTextMetricsW", &[dc, metrics])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(metrics).unwrap(), 8); // tmHeight
        assert_eq!(w.memory.read_u32(metrics + 4).unwrap(), 7); // tmAscent
        assert_eq!(w.memory.read_u32(metrics + 20).unwrap(), 8); // tmAveCharWidth
        assert_eq!(w.memory.read_u16(metrics + 44).unwrap(), 0x20); // tmFirstChar
        assert_ne!(
            w.dispatch(GDI32_MODULE, "CreateFontIndirectW", &[0])
                .unwrap(),
            0
        );
        assert_eq!(
            w.dispatch(GDI32_MODULE, "GetDeviceCaps", &[dc, 8]).unwrap(),
            1280
        );
        assert_eq!(
            w.dispatch(GDI32_MODULE, "GetDeviceCaps", &[dc, 10]).unwrap(),
            720
        );
        assert_eq!(
            w.dispatch(GDI32_MODULE, "GetDeviceCaps", &[dc, 88]).unwrap(),
            96
        );

        // ExtTextOutW rasterises through the shared TextOut path.
        let bitmap = w
            .dispatch(GDI32_MODULE, "CreateCompatibleBitmap", &[dc, 16, 8])
            .unwrap();
        w.dispatch(GDI32_MODULE, "SelectObject", &[dc, bitmap]);
        w.dispatch(GDI32_MODULE, "SetTextColor", &[dc, 0x0000_FF00]);
        w.dispatch(GDI32_MODULE, "SetBkMode", &[dc, 1]);
        let text = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u16(text, u16::from(b'A')).unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "ExtTextOutW", &[dc, 0, 0, 0, 0, text, 1, 0])
                .unwrap(),
            1
        );
        let bits = match w.gdi.get(bitmap) {
            Some(GdiObject::Bitmap { bits, .. }) => *bits,
            other => panic!("expected bitmap, got {other:?}"),
        };
        // 'A' row 0 is 0x20: the third pixel is set.
        assert_eq!(w.memory.read_u32(bits + 2 * 4).unwrap(), 0xFF00_FF00);

        // Rectangle fills with the selected brush.
        let brush = w
            .dispatch(GDI32_MODULE, "CreateSolidBrush", &[0x0000_00FF])
            .unwrap();
        w.dispatch(GDI32_MODULE, "SelectObject", &[dc, brush]);
        assert_eq!(
            w.dispatch(GDI32_MODULE, "Rectangle", &[dc, 0, 0, 4, 4]).unwrap(),
            1
        );
        assert_eq!(w.memory.read_u32(bits).unwrap(), 0xFFFF_0000);

        // Regions combine as rectangles.
        let first = w
            .dispatch(GDI32_MODULE, "CreateRectRgn", &[0, 0, 10, 10])
            .unwrap();
        let second = w
            .dispatch(GDI32_MODULE, "CreateRectRgn", &[5, 5, 20, 20])
            .unwrap();
        let dest = w
            .dispatch(GDI32_MODULE, "CreateRectRgn", &[0, 0, 0, 0])
            .unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "CombineRgn", &[dest, first, second, 2])
                .unwrap(),
            2
        );
        assert!(matches!(
            w.gdi.get(dest),
            Some(GdiObject::Region {
                rect: Some((0, 0, 20, 20))
            })
        ));
        assert_eq!(
            w.dispatch(GDI32_MODULE, "CombineRgn", &[dest, first, second, 1])
                .unwrap(),
            2
        );
        assert!(matches!(
            w.gdi.get(dest),
            Some(GdiObject::Region {
                rect: Some((5, 5, 10, 10))
            })
        ));

        // The gamma ramp starts linear and round-trips through Set.
        let ramp = w.memory.allocate(1536, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "GetDeviceGammaRamp", &[dc, ramp])
                .unwrap(),
            1
        );
        assert_eq!(w.memory.read_u16(ramp + 255 * 2).unwrap(), 0xFF00);
        w.memory.write_u16(ramp + 100 * 2, 0x1234).unwrap();
        assert_eq!(
            w.dispatch(GDI32_MODULE, "SetDeviceGammaRamp", &[dc, ramp])
                .unwrap(),
            1
        );
        let check = w.memory.allocate(1536, Protect::ReadWrite).unwrap();
        w.dispatch(GDI32_MODULE, "GetDeviceGammaRamp", &[dc, check]);
        assert_eq!(w.memory.read_u16(check + 100 * 2).unwrap(), 0x1234);
    }
}
