//! Minimal binary PPM (P6) output and comparison for the golden-image
//! harness. PPM keeps the tools dependency-free; `golden` can also convert any
//! golden file to PNG out of band.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use gfx_core::Surface;

use crate::surface::HeapSurface;

/// Write a P6 PPM from RGB bytes.
pub fn write_ppm(path: &Path, width: u32, height: u32, rgb: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut file = fs::File::create(path)?;
    write!(file, "P6\n{width} {height}\n255\n")?;
    file.write_all(rgb)?;
    Ok(())
}

/// Write a surface as a PPM.
pub fn write_surface_ppm(path: &Path, surface: &HeapSurface) -> io::Result<()> {
    let (w, h) = surface.size();
    write_ppm(path, w, h, &surface.to_rgb())
}

/// Read a P6 PPM back into RGB bytes.
pub fn read_ppm(path: &Path) -> io::Result<(u32, u32, Vec<u8>)> {
    let bytes = fs::read(path)?;
    let mut fields = Vec::with_capacity(3);
    let mut pos;
    // Magic.
    let magic_end = bytes
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "PPM: missing header newline"))?;
    let magic = &bytes[..magic_end];
    if magic != b"P6" {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "PPM: not P6"));
    }
    pos = magic_end + 1;
    while fields.len() < 3 {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < bytes.len() && bytes[pos] == b'#' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let start = pos;
        while pos < bytes.len() && !bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if start == pos {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "PPM: truncated header",
            ));
        }
        let text = core::str::from_utf8(&bytes[start..pos])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "PPM: bad header"))?;
        let value: u32 = text
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "PPM: bad number"))?;
        fields.push(value);
    }
    pos += 1; // single whitespace after maxval
    let (w, h, maxval) = (fields[0], fields[1], fields[2]);
    if maxval != 255 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "PPM: only maxval 255 is supported",
        ));
    }
    let expected = w as usize * h as usize * 3;
    let data = bytes
        .get(pos..pos + expected)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "PPM: truncated pixel data"))?;
    Ok((w, h, data.to_vec()))
}

/// Difference between two RGB images of the same size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageDiff {
    /// Pixels with at least one differing channel.
    pub differing: usize,
    /// Largest absolute channel difference.
    pub max_delta: u8,
    /// Index of the first differing pixel (RGB triple), if any.
    pub first: Option<usize>,
}

impl ImageDiff {
    /// A diff with no differing pixels.
    #[must_use]
    pub const fn is_identical(self) -> bool {
        self.differing == 0
    }
}

/// Compare two RGB buffers of equal length.
///
/// # Panics
/// Panics if the lengths differ; callers compare same-sized renders.
#[must_use]
pub fn compare_rgb(a: &[u8], b: &[u8]) -> ImageDiff {
    assert_eq!(a.len(), b.len(), "image sizes differ");
    let mut diff = ImageDiff::default();
    for (i, (pa, pb)) in a.chunks_exact(3).zip(b.chunks_exact(3)).enumerate() {
        let mut differs = false;
        for c in 0..3 {
            let d = pa[c].abs_diff(pb[c]);
            if d != 0 {
                differs = true;
                diff.max_delta = diff.max_delta.max(d);
            }
        }
        if differs {
            diff.differing += 1;
            if diff.first.is_none() {
                diff.first = Some(i);
            }
        }
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppm_round_trip() {
        let dir = std::env::temp_dir().join("gfx-tools-ppm-test");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.ppm");
        let rgb: Vec<u8> = (0..2 * 3 * 3).map(|i| (i * 7) as u8).collect();
        write_ppm(&path, 2, 3, &rgb).unwrap();
        let (w, h, back) = read_ppm(&path).unwrap();
        assert_eq!((w, h), (2, 3));
        assert_eq!(back, rgb);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_reports_first_and_max() {
        let a = [0u8, 0, 0, 10, 10, 10];
        let b = [0u8, 0, 0, 13, 10, 10];
        let d = compare_rgb(&a, &b);
        assert_eq!(d.differing, 1);
        assert_eq!(d.max_delta, 3);
        assert_eq!(d.first, Some(1));
        assert!(compare_rgb(&a, &a).is_identical());
    }
}
