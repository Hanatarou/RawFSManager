//! The dates of the files as Windows takes them: FILETIME (100 ns since
//! 1601, UTC). Every volume format hands over UTC except classic HFS, which
//! keeps the clock of the Mac that wrote it ([`local_to_utc`]). A date that
//! Windows cannot hold (a damaged volume) is no date.

use crate::fs_core::Stamp;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds between 1601 and 1970.
const EPOCH_1601: i64 = 11_644_473_600;

/// `stamp` in 100 ns units since 1601; `None` when it does not fit.
pub fn filetime((secs, nanos): Stamp) -> Option<i64> {
    let ticks = secs
        .checked_add(EPOCH_1601)?
        .checked_mul(10_000_000)?
        .checked_add(i64::from(nanos / 100))?;
    (ticks > 0).then_some(ticks)
}

/// `stamp` for the standard library (the dates of an extracted file).
pub fn system_time(stamp: Stamp) -> Option<SystemTime> {
    filetime(stamp)?;
    let (secs, nanos) = stamp;
    let whole = Duration::from_secs(secs.unsigned_abs());
    let base = if secs < 0 { UNIX_EPOCH.checked_sub(whole) } else { UNIX_EPOCH.checked_add(whole) };
    base?.checked_add(Duration::from_nanos(u64::from(nanos.min(999_999_999))))
}

#[cfg(windows)]
#[allow(unsafe_code)] // Time zone and format FFI (windows-sys), each call SAFETY-commented.
mod win {
    use super::{EPOCH_1601, Stamp, filetime};
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::Globalization::{DATE_SHORTDATE, GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx,
        TzSpecificLocalTimeToSystemTimeEx,
    };

    fn parts(stamp: Stamp) -> Option<SYSTEMTIME> {
        let ticks = filetime(stamp)? as u64;
        let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
        let mut st = SYSTEMTIME::default();
        // SAFETY: both structures are locals of the right type.
        (unsafe { FileTimeToSystemTime(&ft, &mut st) } != 0).then_some(st)
    }

    /// A time written as the local clock, in UTC, by the zone of this
    /// computer and its summer time rules of that year.
    pub fn local_to_utc(stamp: Stamp) -> Option<Stamp> {
        let local = parts(stamp)?;
        let mut utc = SYSTEMTIME::default();
        let mut ft = FILETIME::default();
        // SAFETY: a null zone means the current one; the rest are locals.
        let ok = unsafe {
            TzSpecificLocalTimeToSystemTimeEx(std::ptr::null(), &local, &mut utc) != 0
                && SystemTimeToFileTime(&utc, &mut ft) != 0
        };
        let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
        ok.then(|| ((ticks / 10_000_000) as i64 - EPOCH_1601, stamp.1))
    }

    /// The short date and the time of `stamp` in the time zone and the
    /// regional format of the user, as Explorer shows them; empty when
    /// Windows cannot hold the date.
    pub fn display(stamp: Stamp) -> String {
        let Some(utc) = parts(stamp) else { return String::new() };
        let mut local = SYSTEMTIME::default();
        // SAFETY: a null zone means the current one; the rest are locals.
        if unsafe { SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, &mut local) } == 0 {
            return String::new();
        }
        let mut date = [0u16; 80];
        let mut time = [0u16; 80];
        // SAFETY: a null locale name is the user default; the buffers go
        // with their lengths.
        let (d, t) = unsafe {
            (
                GetDateFormatEx(
                    std::ptr::null(),
                    DATE_SHORTDATE,
                    &local,
                    std::ptr::null(),
                    date.as_mut_ptr(),
                    date.len() as i32,
                    std::ptr::null(),
                ),
                GetTimeFormatEx(
                    std::ptr::null(),
                    TIME_NOSECONDS,
                    &local,
                    std::ptr::null(),
                    time.as_mut_ptr(),
                    time.len() as i32,
                ),
            )
        };
        // The counts include the terminating zero.
        let text = |buf: &[u16], n: i32| String::from_utf16_lossy(&buf[..(n.max(1) - 1) as usize]);
        format!("{} {}", text(&date, d), text(&time, t)).trim().to_string()
    }
}

#[cfg(windows)]
pub use win::{display, local_to_utc};

/// The tools built for other systems have no Windows zone rules: the time
/// is kept as it is.
#[cfg(not(windows))]
pub fn local_to_utc(stamp: Stamp) -> Option<Stamp> {
    Some(stamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_become_filetimes_only_when_windows_holds_them() {
        assert_eq!(filetime((0, 0)), Some(116_444_736_000_000_000));
        assert_eq!(filetime((1, 250)), Some(116_444_736_010_000_002));
        assert_eq!(filetime((-EPOCH_1601, 0)), None);
        assert_eq!(filetime((i64::MAX, 0)), None);
        assert_eq!(system_time((i64::MAX, 0)), None);
        assert_eq!(system_time((-1, 0)), UNIX_EPOCH.checked_sub(Duration::from_secs(1)));
    }
}
