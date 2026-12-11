//! Time APIs — the `time` family.
//!
//! Two clocks are modelled:
//!
//! * a **monotonic tick clock** (`GetTickCount` / `GetTickCount64`,
//!   `QueryPerformanceCounter`, `timeGetTime`) anchored at `Win32`
//!   construction, backed by `std::time::Instant`, so it never goes
//!   backwards and `Sleep` (a scheduling request, never a host sleep)
//!   cannot distort it;
//! * the **wall clock** (`GetSystemTime*` / `GetLocalTime` /
//!   `GetSystemTimeAsFileTime`), read from the host `SystemTime` at call
//!   time.  Local time has no timezone database in this runtime and is
//!   reported as UTC — documented, deterministic, and sufficient for
//!   guests that only need a plausible timestamp.
//!
//! All struct writers validate the guest destination through the memory
//! manager and report failures via `GetLastError` at the API layer.

use std::time::{SystemTime, UNIX_EPOCH};

use nexarch_common::{GuestMemory, Result};

use crate::error_codes::{PERFORMANCE_FREQUENCY, TICKS_BETWEEN_EPOCHS};
use crate::memory::WindowsMemory;

/// Milliseconds since the Unix epoch for `time` (saturating at 0).
#[must_use]
pub fn unix_time_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Convert Unix milliseconds to a Windows `FILETIME` (100-ns ticks since
/// 1601-01-01).
#[must_use]
pub fn unix_ms_to_filetime(unix_ms: u64) -> u64 {
    unix_ms
        .saturating_mul(10_000)
        .saturating_add(TICKS_BETWEEN_EPOCHS)
}

/// Convert a `FILETIME` back to Unix milliseconds (saturating at 0).
#[must_use]
pub fn filetime_to_unix_ms(filetime: u64) -> u64 {
    filetime.saturating_sub(TICKS_BETWEEN_EPOCHS) / 10_000
}

/// Broken-down UTC calendar fields of a Unix-ms timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrokenDownTime {
    /// Year (e.g. 2026).
    pub year: u16,
    /// Month 1..=12.
    pub month: u16,
    /// Day of week 0..=6 (0 = Sunday).
    pub day_of_week: u16,
    /// Day of month 1..=31.
    pub day: u16,
    /// Hour 0..=23 (UTC).
    pub hour: u16,
    /// Minute 0..=59.
    pub minute: u16,
    /// Second 0..=59.
    pub second: u16,
    /// Milliseconds 0..=999.
    pub milliseconds: u16,
}

/// Break a Unix-ms timestamp down into UTC fields (proleptic Gregorian,
/// Howard Hinnant's civil-from-days algorithm; no leap seconds).
#[must_use]
pub fn break_down_utc(unix_ms: u64) -> BrokenDownTime {
    let seconds = unix_ms / 1000;
    let milliseconds = (unix_ms % 1000) as u16;
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX);
    let day_seconds = seconds % 86_400;
    // 1970-01-01 was a Thursday (4, with Sunday=0).
    let day_of_week = ((days + 4).rem_euclid(7)) as u16;

    // civil_from_days (days since 1970-01-01 → shift epoch to 0000-03-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11], March=0
    let day = (doy - (153 * mp + 2) / 5 + 1) as u16; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u16; // [1, 12]
    let year = if month <= 2 { y + 1 } else { y };

    BrokenDownTime {
        year: u16::try_from(year).unwrap_or(u16::MAX),
        month,
        day_of_week,
        day,
        hour: (day_seconds / 3600) as u16,
        minute: ((day_seconds % 3600) / 60) as u16,
        second: (day_seconds % 60) as u16,
        milliseconds,
    }
}

/// Write an 8-byte `FILETIME` at `ptr`.
pub fn write_filetime(memory: &mut WindowsMemory, ptr: u64, filetime: u64) -> Result<()> {
    memory.write_u64(ptr, filetime)
}

/// Write a 16-byte `SYSTEMTIME` (eight `u16`s) at `ptr`.
pub fn write_systemtime(memory: &mut WindowsMemory, ptr: u64, t: &BrokenDownTime) -> Result<()> {
    let fields = [
        t.year,
        t.month,
        t.day_of_week,
        t.day,
        t.hour,
        t.minute,
        t.second,
        t.milliseconds,
    ];
    for (i, field) in fields.iter().enumerate() {
        memory.write_u16(ptr.saturating_add(i as u64 * 2), *field)?;
    }
    Ok(())
}

/// `QueryPerformanceCounter` value for an elapsed millisecond count at
/// [`PERFORMANCE_FREQUENCY`].
#[must_use]
pub fn performance_counter_for_elapsed_ms(elapsed_ms: u64) -> u64 {
    elapsed_ms.saturating_mul(PERFORMANCE_FREQUENCY / 1000)
}

/// `QueryPerformanceFrequency` value reported by this runtime.
#[must_use]
pub const fn performance_frequency() -> u64 {
    PERFORMANCE_FREQUENCY
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    #[test]
    fn filetime_round_trip() {
        assert_eq!(unix_ms_to_filetime(0), TICKS_BETWEEN_EPOCHS);
        for ms in [0u64, 1, 86_400_000, 1_700_000_000_000] {
            assert_eq!(filetime_to_unix_ms(unix_ms_to_filetime(ms)), ms);
        }
        // pre-1601 / tiny FILETIMEs saturate instead of wrapping
        assert_eq!(filetime_to_unix_ms(0), 0);
    }

    #[test]
    fn break_down_known_dates() {
        // Unix epoch: 1970-01-01 Thursday 00:00:00.000 UTC.
        let t = break_down_utc(0);
        assert_eq!((t.year, t.month, t.day, t.day_of_week), (1970, 1, 1, 4));
        assert_eq!((t.hour, t.minute, t.second, t.milliseconds), (0, 0, 0, 0));
        // 2024-02-29 12:34:56.789 UTC (leap day).
        let ms = 1_709_210_096_789u64;
        let t = break_down_utc(ms);
        assert_eq!((t.year, t.month, t.day), (2024, 2, 29));
        assert_eq!(
            (t.hour, t.minute, t.second, t.milliseconds),
            (12, 34, 56, 789)
        );
        // 2000-01-01 was a Saturday (6).
        assert_eq!(break_down_utc(946_684_800_000).day_of_week, 6);
    }

    #[test]
    fn guest_struct_writers() {
        let mut m = WindowsMemory::new();
        let base = m.allocate(0x1000, Protect::ReadWrite).unwrap();
        let t = break_down_utc(1_709_207_696_789);
        write_systemtime(&mut m, base, &t).unwrap();
        assert_eq!(m.read_u16(base).unwrap(), 2024);
        assert_eq!(m.read_u16(base + 2).unwrap(), 2);
        assert_eq!(m.read_u16(base + 14).unwrap(), 789);
        write_filetime(&mut m, base + 0x100, 0x1234).unwrap();
        assert_eq!(m.read_u64(base + 0x100).unwrap(), 0x1234);
        assert!(write_u64_fails(&mut m));
        assert_eq!(performance_counter_for_elapsed_ms(3), 30_000);
    }

    fn write_u64_fails(m: &mut WindowsMemory) -> bool {
        write_filetime(m, 0xDEAD_0000, 1).is_err()
    }
}
