//! Demand-paged access to a packed asset (`.pak`) file.
//!
//! The file is never read wholesale. Each 64 KiB page is `mmap`ed on first use
//! and `munmap`ed on eviction, so resident memory is exactly the live page set
//! and the kernel can reclaim file-backed pages without swap.

use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use gfx_core::{GfxError, Result};

/// Page granularity of a `.pak` file.
pub const PAK_PAGE_SIZE: usize = 64 * 1024;

struct PageState {
    ptr: *mut u8,
    mapped_len: usize,
    last_use: u64,
    resident: bool,
    pinned: bool,
}

impl PageState {
    const fn vacant() -> Self {
        Self {
            ptr: core::ptr::null_mut(),
            mapped_len: 0,
            last_use: 0,
            resident: false,
            pinned: false,
        }
    }
}

/// A demand-paged view of a `.pak` file.
pub struct Pak {
    file: File,
    file_len: usize,
    pages: Vec<PageState>,
    resident_bytes: usize,
}

// SAFETY: `Pak` owns its `File` and all page mappings. `&mut` is required to
// map or evict, and `Send` moves that exclusive ownership to the new thread.
unsafe impl Send for Pak {}
// SAFETY: `&Pak` methods only read metadata and do not touch the raw page
// pointers; `page` requires `&mut`.
unsafe impl Sync for Pak {}

impl Pak {
    /// Open a `.pak` file without mapping any of it.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let file_len = usize::try_from(file.metadata()?.len())
            .map_err(|_| GfxError::Io("pak file too large for this platform".into()))?;
        let page_count = file_len.div_ceil(PAK_PAGE_SIZE);
        let pages = (0..page_count).map(|_| PageState::vacant()).collect();
        Ok(Self {
            file,
            file_len,
            pages,
            resident_bytes: 0,
        })
    }

    /// Total file length in bytes.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.file_len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.file_len == 0
    }

    /// Page granularity in bytes.
    #[must_use]
    pub const fn page_size(&self) -> usize {
        PAK_PAGE_SIZE
    }

    #[must_use]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Map `index` if needed, mark it used at `frame`, and return its bytes.
    ///
    /// The last page may be shorter than [`PAK_PAGE_SIZE`].
    pub fn page(&mut self, index: usize, frame: u64) -> Result<&[u8]> {
        if index >= self.pages.len() {
            return Err(GfxError::Other(format!(
                "pak page index {index} out of range"
            )));
        }
        let offset = index * PAK_PAGE_SIZE;
        let len = (self.file_len - offset).min(PAK_PAGE_SIZE);
        let fd = self.file.as_raw_fd();
        let page = &mut self.pages[index];

        if !page.resident {
            // SAFETY: the fd stays open for the lifetime of `self`, `len > 0`
            // (an in-range page always has at least one byte), and `offset` is
            // a multiple of 64 KiB, hence page-aligned for every supported OS
            // page size. `MAP_FAILED` is checked before the pointer is stored.
            let ptr = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    fd,
                    offset as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(GfxError::Io(std::io::Error::last_os_error().to_string()));
            }
            page.ptr = ptr.cast::<u8>();
            page.mapped_len = len;
            page.resident = true;
            self.resident_bytes += len;
        }

        page.last_use = frame;
        // SAFETY: the page is resident, so `ptr` is a live read-only mapping of
        // `mapped_len >= len` bytes; the mapping is not mutated while borrowed.
        Ok(unsafe { core::slice::from_raw_parts(page.ptr, len) })
    }

    /// Evict least-recently-used non-pinned resident pages until at least
    /// `target_bytes` have been unmapped (or no victim remains). Returns the
    /// number of bytes freed.
    pub fn evict_lru(&mut self, target_bytes: usize) -> usize {
        let mut freed = 0;
        while freed < target_bytes {
            let mut victim = None;
            let mut oldest = u64::MAX;
            for (i, page) in self.pages.iter().enumerate() {
                if page.resident && !page.pinned && page.last_use < oldest {
                    oldest = page.last_use;
                    victim = Some(i);
                }
            }
            let Some(i) = victim else {
                break;
            };
            let page = &mut self.pages[i];
            let len = page.mapped_len;
            // SAFETY: `ptr`/`mapped_len` are exactly the values from the
            // successful `mmap` and the page is still resident.
            unsafe {
                libc::munmap(page.ptr.cast(), len);
            }
            page.ptr = core::ptr::null_mut();
            page.mapped_len = 0;
            page.resident = false;
            self.resident_bytes = self.resident_bytes.saturating_sub(len);
            freed += len;
        }
        freed
    }

    /// Bytes currently mapped for resident pages.
    #[must_use]
    pub const fn resident_bytes(&self) -> usize {
        self.resident_bytes
    }

    /// Whether `index` is currently mapped.
    #[must_use]
    pub fn is_resident(&self, index: usize) -> bool {
        self.pages.get(index).is_some_and(|p| p.resident)
    }

    /// Prevent `index` from being chosen by [`Pak::evict_lru`].
    pub fn pin(&mut self, index: usize) {
        if let Some(page) = self.pages.get_mut(index) {
            page.pinned = true;
        }
    }

    /// Allow `index` to be evicted again.
    pub fn unpin(&mut self, index: usize) {
        if let Some(page) = self.pages.get_mut(index) {
            page.pinned = false;
        }
    }

    #[must_use]
    pub fn is_pinned(&self, index: usize) -> bool {
        self.pages.get(index).is_some_and(|p| p.pinned)
    }
}

impl Drop for Pak {
    fn drop(&mut self) {
        for page in &mut self.pages {
            if page.resident {
                // SAFETY: resident pages hold exactly one live mapping each.
                unsafe {
                    libc::munmap(page.ptr.cast(), page.mapped_len);
                }
                page.resident = false;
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
            "gfx-mem-pak-{tag}-{}-{nanos}-{n}",
            std::process::id()
        ))
    }

    fn make_pak(tag: &str) -> (PathBuf, Vec<u8>) {
        let path = temp_path(tag);
        let len = PAK_PAGE_SIZE * 2 + 1000;
        let data: Vec<u8> = (0..len).map(|i| ((i * 7 + i / 13) % 256) as u8).collect();
        let mut f = File::create(&path).unwrap();
        f.write_all(&data).unwrap();
        f.sync_all().unwrap();
        (path, data)
    }

    #[test]
    fn pages_map_on_demand_with_contents() {
        let (path, data) = make_pak("contents");
        let mut pak = Pak::open(&path).unwrap();
        assert_eq!(pak.len(), data.len());
        assert_eq!(pak.page_size(), PAK_PAGE_SIZE);
        assert_eq!(pak.page_count(), 3);
        assert_eq!(pak.resident_bytes(), 0);

        {
            let p0 = pak.page(0, 1).unwrap();
            assert_eq!(p0.len(), PAK_PAGE_SIZE);
            assert_eq!(p0, &data[..PAK_PAGE_SIZE]);
        }
        {
            let p2 = pak.page(2, 2).unwrap();
            assert_eq!(p2.len(), 1000);
            assert_eq!(p2, &data[PAK_PAGE_SIZE * 2..]);
        }
        assert_eq!(pak.resident_bytes(), PAK_PAGE_SIZE + 1000);
        assert!(pak.is_resident(0));
        assert!(!pak.is_resident(1));

        // Re-access keeps the page resident (no double count).
        let _ = pak.page(0, 3).unwrap();
        assert_eq!(pak.resident_bytes(), PAK_PAGE_SIZE + 1000);

        assert!(pak.page(3, 4).is_err());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn eviction_frees_bytes_and_remaps() {
        let (path, data) = make_pak("evict");
        let mut pak = Pak::open(&path).unwrap();
        let _ = pak.page(0, 10).unwrap();
        let _ = pak.page(1, 20).unwrap();
        let _ = pak.page(2, 30).unwrap();
        let full = PAK_PAGE_SIZE * 2 + 1000;
        assert_eq!(pak.resident_bytes(), full);

        // Page 0 is least recently used.
        let freed = pak.evict_lru(1);
        assert_eq!(freed, PAK_PAGE_SIZE);
        assert_eq!(pak.resident_bytes(), full - PAK_PAGE_SIZE);
        assert!(!pak.is_resident(0));
        assert!(pak.is_resident(1));

        // Evict everything else.
        let freed = pak.evict_lru(usize::MAX);
        assert_eq!(freed, PAK_PAGE_SIZE + 1000);
        assert_eq!(pak.resident_bytes(), 0);

        // A remap after eviction still returns the correct bytes.
        {
            let p0 = pak.page(0, 40).unwrap();
            assert_eq!(p0, &data[..PAK_PAGE_SIZE]);
        }
        assert_eq!(pak.resident_bytes(), PAK_PAGE_SIZE);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pinned_pages_survive_eviction() {
        let (path, data) = make_pak("pin");
        let mut pak = Pak::open(&path).unwrap();
        let _ = pak.page(0, 1).unwrap();
        let _ = pak.page(1, 2).unwrap();
        pak.pin(1);
        assert!(pak.is_pinned(1));

        let freed = pak.evict_lru(usize::MAX);
        assert_eq!(freed, PAK_PAGE_SIZE);
        assert_eq!(pak.resident_bytes(), PAK_PAGE_SIZE);
        assert!(!pak.is_resident(0));
        assert!(pak.is_resident(1));

        {
            let p1 = pak.page(1, 3).unwrap();
            assert_eq!(p1, &data[PAK_PAGE_SIZE..PAK_PAGE_SIZE * 2]);
        }

        pak.unpin(1);
        let freed = pak.evict_lru(usize::MAX);
        assert_eq!(freed, PAK_PAGE_SIZE);
        assert_eq!(pak.resident_bytes(), 0);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_file_has_no_pages() {
        let path = temp_path("empty");
        File::create(&path).unwrap().sync_all().unwrap();
        let mut pak = Pak::open(&path).unwrap();
        assert_eq!(pak.page_count(), 0);
        assert!(pak.is_empty());
        assert_eq!(pak.resident_bytes(), 0);
        assert!(pak.page(0, 1).is_err());
        assert_eq!(pak.evict_lru(1), 0);
        let _ = std::fs::remove_file(&path);
    }
}
