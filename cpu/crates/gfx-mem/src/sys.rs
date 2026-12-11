//! Platform helpers shared by the memory modules.

/// The host page size, used to turn `/proc` page counts into bytes and to align
/// `mmap` offsets.
#[cfg(unix)]
pub(crate) fn page_size() -> usize {
    // SAFETY: `sysconf` is thread-safe and `_SC_PAGESIZE` is a required POSIX
    // name; it does not touch any caller-owned memory.
    let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if p > 0 { p as usize } else { 4096 }
}

#[cfg(not(unix))]
pub(crate) fn page_size() -> usize {
    4096
}
