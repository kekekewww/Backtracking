//! What the clock on the user's wall says, for the names of files and for logs.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Calendar fields of one moment, in the user's time zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// `2026-12-22 14:03:05`
impl fmt::Display for LocalTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second,
        )
    }
}

impl LocalTime {
    /// Local wall-clock time, or UTC where the platform cannot report it.
    pub fn now() -> Self {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        local_time(seconds).unwrap_or_else(|| Self::from_utc_seconds(seconds))
    }

    fn from_utc_seconds(seconds: u64) -> Self {
        let days = (seconds / 86_400) as i64;
        let time = (seconds % 86_400) as u32;
        // Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's civil_from_days).
        let shifted = days + 719_468;
        let era = shifted.div_euclid(146_097);
        let day_of_era = shifted.rem_euclid(146_097);
        let year_of_era =
            (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let shifted_month = (5 * day_of_year + 2) / 153;
        let month = if shifted_month < 10 {
            shifted_month + 3
        } else {
            shifted_month - 9
        };
        Self {
            year: (year_of_era + era * 400 + i64::from(month <= 2)) as i32,
            month: month as u32,
            day: (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32,
            hour: time / 3_600,
            minute: time / 60 % 60,
            second: time % 60,
        }
    }
}

// The core has no dependencies, so local time comes straight from the platform.
#[cfg(windows)]
fn local_time(_seconds: u64) -> Option<LocalTime> {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTimeFields {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(time: *mut SystemTimeFields);
    }
    let mut fields = SystemTimeFields::default();
    // SAFETY: GetLocalTime fills the SYSTEMTIME it is given and cannot fail.
    unsafe { GetLocalTime(&mut fields) };
    (fields.month != 0).then(|| LocalTime {
        year: i32::from(fields.year),
        month: u32::from(fields.month),
        day: u32::from(fields.day),
        hour: u32::from(fields.hour),
        minute: u32::from(fields.minute),
        second: u32::from(fields.second),
    })
}

// Every 64-bit Unix has a 64-bit `time_t`. Other Unix targets fall back to UTC.
#[cfg(all(unix, target_pointer_width = "64"))]
fn local_time(seconds: u64) -> Option<LocalTime> {
    use std::ffi::{c_char, c_int, c_long};

    // `struct tm` as laid out by glibc, musl and the BSD family (macOS included).
    #[repr(C)]
    struct Tm {
        second: c_int,
        minute: c_int,
        hour: c_int,
        day: c_int,
        month: c_int,
        year: c_int,
        weekday: c_int,
        day_of_year: c_int,
        daylight_saving: c_int,
        utc_offset: c_long,
        zone: *const c_char,
        // Slack for a C library whose `struct tm` carries more than the fields above.
        reserve: [u64; 8],
    }
    extern "C" {
        fn localtime_r(time: *const i64, result: *mut Tm) -> *mut Tm;
    }
    let time = i64::try_from(seconds).ok()?;
    let mut fields = std::mem::MaybeUninit::<Tm>::zeroed();
    // SAFETY: both pointers are valid for the call, and `localtime_r` writes only a `struct tm`,
    // which is no larger than `Tm`. A zeroed `Tm` is a valid value should a field stay unwritten.
    let fields = unsafe {
        if localtime_r(&time, fields.as_mut_ptr()).is_null() {
            return None;
        }
        fields.assume_init()
    };
    Some(LocalTime {
        year: fields.year.checked_add(1_900)?,
        month: u32::try_from(fields.month.checked_add(1)?).ok()?,
        day: u32::try_from(fields.day).ok()?,
        hour: u32::try_from(fields.hour).ok()?,
        minute: u32::try_from(fields.minute).ok()?,
        second: u32::try_from(fields.second).ok()?,
    })
}

#[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
fn local_time(_seconds: u64) -> Option<LocalTime> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_reads_as_date_and_time_of_day() {
        let time = LocalTime {
            year: 2026,
            month: 12,
            day: 2,
            hour: 4,
            minute: 3,
            second: 5,
        };
        assert_eq!(time.to_string(), "2026-12-02 04:03:05");
    }

    #[test]
    fn utc_fallback_converts_epoch_seconds_to_calendar_fields() {
        let fields = |seconds| {
            let time = LocalTime::from_utc_seconds(seconds);
            (
                time.year,
                time.month,
                time.day,
                time.hour,
                time.minute,
                time.second,
            )
        };
        assert_eq!(fields(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(fields(951_782_399), (2000, 2, 28, 23, 59, 59));
        assert_eq!(fields(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(fields(1_700_000_000), (2023, 11, 14, 22, 13, 20));
        assert_eq!(fields(4_102_444_799), (2099, 12, 31, 23, 59, 59));
    }

    #[test]
    fn now_is_the_local_wall_clock() {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let local = local_time(seconds).expect("this platform reports local time");
        let utc = LocalTime::from_utc_seconds(seconds);
        assert!((1..=12).contains(&local.month) && (1..=31).contains(&local.day));
        assert!(local.hour < 24 && local.minute < 60 && local.second < 61);
        // Time zones sit within a day of UTC, on quarter-hour offsets.
        let date = |time: LocalTime| (time.year, time.month, time.day);
        let minutes = |time: LocalTime| i64::from(time.hour) * 60 + i64::from(time.minute);
        let day_shift = match date(local).cmp(&date(utc)) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
        let offset = minutes(local) + day_shift * 1_440 - minutes(utc);
        assert!(
            (-12 * 60..=14 * 60).contains(&offset),
            "offset {offset} min"
        );
        // The two clocks are read a moment apart, so the minute may have ticked over.
        assert!(
            matches!(offset.rem_euclid(15), 0 | 1 | 14),
            "offset {offset} min"
        );
    }
}
