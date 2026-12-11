//! Read-only file mapping.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;

use crate::sys::page_size;

/// A read-only `mmap` of a file (or a byte range of one).
///
/// The mapping is `PROT_READ | MAP_PRIVATE`, so its pages are file-backed and
/// reclaimable by the kernel without swap.
pub struct MmapRegion {
    base: *mut u8,
    map_len: usize,
    delta: usize,
    len: usize,
}

// SAFETY: the region is immutable for its whole lifetime and owns its mapping;
// moving it between threads cannot alias a `&mut`.
unsafe impl Send for MmapRegion {}
// SAFETY: `as_slice` only ever hands out `&[u8]` over immutable file bytes.
unsafe impl Sync for MmapRegion {}

impl MmapRegion {
    /// Map `len` bytes starting at `offset` of `file`.
    ///
    /// `offset` need not be page-aligned; the mapping is aligned down and the
    /// returned slice starts at the requested offset.
    pub fn map_file(file: &File, offset: u64, len: usize) -> io::Result<Self> {
        let file_len = file.metadata()?.len();
        if offset > file_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "mmap offset past end of file",
            ));
        }
        if (len as u64) > file_len - offset {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "mmap length past end of file",
            ));
        }
        if len == 0 {
            return Ok(Self {
                base: core::ptr::null_mut(),
                map_len: 0,
                delta: 0,
                len: 0,
            });
        }

        let page = page_size() as u64;
        let delta = (offset % page) as usize;
        let aligned = offset - delta as u64;
        let map_len = len
            .checked_add(delta)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "mmap length overflow"))?;

        // SAFETY: the fd is valid for the duration of the call, `map_len > 0`,
        // and `aligned` is page-aligned. `PROT_READ`/`MAP_PRIVATE` gives a
        // read-only file-backed mapping; the returned pointer is checked for
        // `MAP_FAILED` before use.
        let ptr = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                map_len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                aligned as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            base: ptr.cast::<u8>(),
            map_len,
            delta,
            len,
        })
    }

    /// The mapped bytes.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: `base` is a live mapping of `map_len >= delta + len` bytes and
        // is never mutated while `self` exists.
        unsafe { core::slice::from_raw_parts(self.base.add(self.delta), self.len) }
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for MmapRegion {
    fn drop(&mut self) {
        if self.map_len != 0 {
            // SAFETY: `base`/`map_len` are exactly the values returned by the
            // successful `mmap` above and have not been unmapped.
            unsafe {
                libc::munmap(self.base.cast(), self.map_len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!(
            "gfx-mem-mmap-{tag}-{}-{nanos}-{n}",
            std::process::id()
        ))
    }

    fn write_file(path: &PathBuf, bytes: &[u8]) {
        let mut f = File::create(path).unwrap();
        f.write_all(bytes).unwrap();
        f.sync_all().unwrap();
    }

    #[test]
    fn maps_file_contents() {
        let path = temp_path("full");
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        write_file(&path, &data);

        let file = File::open(&path).unwrap();
        let region = MmapRegion::map_file(&file, 0, data.len()).unwrap();
        assert_eq!(region.len(), data.len());
        assert_eq!(region.as_slice(), &data[..]);
        drop(region);

        // Sub-range with an unaligned offset.
        let region = MmapRegion::map_file(&file, 3, 7).unwrap();
        assert_eq!(region.as_slice(), &data[3..10]);
        drop(region);

        let empty = MmapRegion::map_file(&file, 0, 0).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.as_slice(), &[]);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rejects_out_of_bounds() {
        let path = temp_path("bounds");
        write_file(&path, &[1, 2, 3, 4]);
        let file = File::open(&path).unwrap();
        assert!(MmapRegion::map_file(&file, 5, 0).is_err());
        assert!(MmapRegion::map_file(&file, 2, 3).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
