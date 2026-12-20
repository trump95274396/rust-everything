use std::time::{SystemTime, UNIX_EPOCH};

/// Number of 100-nanosecond ticks per second.
pub const TICKS_PER_SEC: i64 = 10_000_000;
/// Difference between Windows FILETIME epoch (1601-01-01) and Unix epoch (1970-01-01) in seconds.
pub const WINDOWS_TO_UNIX_EPOCH_SECS: i64 = 11_644_473_600;
/// Seconds per day.
pub const SECS_PER_DAY: i64 = 86_400;

/// Converts a `SystemTime` to Windows FILETIME (100ns ticks since 1601-01-01 UTC).
pub fn system_time_to_filetime(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => {
            let secs = d.as_secs() as i64 + WINDOWS_TO_UNIX_EPOCH_SECS;
            secs.saturating_mul(TICKS_PER_SEC)
                .saturating_add((d.subsec_nanos() / 100) as i64)
        }
        Err(_) => 0,
    }
}

/// Returns the current UTC time as Windows FILETIME.
pub fn now_filetime() -> i64 {
    system_time_to_filetime(SystemTime::now())
}

/// Converts Unix timestamp (seconds) to Windows FILETIME.
#[inline]
pub const fn unix_secs_to_filetime(unix_secs: i64) -> i64 {
    (unix_secs + WINDOWS_TO_UNIX_EPOCH_SECS) * TICKS_PER_SEC
}

/// Converts Windows FILETIME to Unix timestamp (seconds).
#[inline]
pub const fn filetime_to_unix_secs(ft: i64) -> i64 {
    ft / TICKS_PER_SEC - WINDOWS_TO_UNIX_EPOCH_SECS
}

/// Converts civil date `(year, month 1..=12, day 1..=31)` to days since 1970-01-01 (Howard Hinnant algorithm).
pub const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Converts days since 1970-01-01 to civil `(year, month 1..=12, day 1..=31)`.
pub const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Returns the local machine's current UTC offset in seconds (e.g., `+28800` for UTC+8,
/// `-14400` for EDT/UTC-4). Uses Windows `GetTimeZoneInformation` (including active DST bias)
/// on Windows, and falls back to `0` (UTC) on non-Windows platforms.
#[cfg(windows)]
pub fn local_utc_offset_secs() -> i64 {
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

    let mut tzi = TIME_ZONE_INFORMATION::default();
    // SAFETY: `tzi` is a valid writable `TIME_ZONE_INFORMATION` struct.
    let state = unsafe { GetTimeZoneInformation(&mut tzi) };
    // Windows defines `UTC = local_time + bias` (in minutes):
    // state 0 = UNKNOWN, 1 = STANDARD, 2 = DAYLIGHT, u32::MAX = INVALID.
    let total_bias_mins: i64 = match state {
        1 => (tzi.Bias as i64).saturating_add(tzi.StandardBias as i64),
        2 => (tzi.Bias as i64).saturating_add(tzi.DaylightBias as i64),
        0 => tzi.Bias as i64,
        _ => return 0,
    };
    -total_bias_mins.saturating_mul(60)
}

/// Returns the local machine's current UTC offset in seconds (falls back to `0` on non-Windows).
#[cfg(not(windows))]
pub fn local_utc_offset_secs() -> i64 {
    0
}

/// Formats a Windows FILETIME as `YYYY-MM-DD HH:MM` using the supplied UTC offset in seconds.
pub fn format_filetime(ft: i64, tz_bias_secs: i64) -> String {
    if ft <= 0 {
        return String::new();
    }
    let unix_secs = filetime_to_unix_secs(ft).saturating_add(tz_bias_secs);
    let days = unix_secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = unix_secs.rem_euclid(SECS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

/// Parses `YYYY-MM-DD` or `YYYY/MM/DD` into `(start_of_day_ft, end_of_day_ft)` in UTC.
///
/// `end_of_day_ft` is inclusive to the exact last 100ns tick of the day (`next_day_start - 1`).
pub fn parse_date_ymd(s: &str) -> Option<(i64, i64)> {
    parse_date_ymd_with_offset(s, 0)
}

/// Parses `YYYY-MM-DD` or `YYYY/MM/DD` as a local calendar date with `tz_offset_secs`
/// (`local = utc + tz_offset_secs`), returning inclusive UTC FILETIME bounds.
pub fn parse_date_ymd_with_offset(s: &str, tz_offset_secs: i64) -> Option<(i64, i64)> {
    let parts: Vec<&str> = s.split(['-', '/']).collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i64 = parts[0].parse().ok()?;
    let m: u32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(1601..=9999).contains(&y) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    // Reject impossible dates such as 2026-02-30 or 2026-04-31.
    if civil_from_days(days) != (y, m, d) {
        return None;
    }
    let start_unix = days
        .checked_mul(SECS_PER_DAY)?
        .checked_sub(tz_offset_secs)?;
    let next_unix = (days + 1)
        .checked_mul(SECS_PER_DAY)?
        .checked_sub(tz_offset_secs)?;
    let start = unix_secs_to_filetime(start_unix);
    let end = unix_secs_to_filetime(next_unix) - 1;
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_civil_calendar_roundtrip() {
        let days = days_from_civil(2026, 12, 17);
        assert_eq!(civil_from_days(days), (2026, 12, 17));
        let ft = unix_secs_to_filetime(days * SECS_PER_DAY + 10 * 3600 + 30 * 60);
        assert_eq!(format_filetime(ft, 0), "2026-12-17 10:30");
        assert_eq!(format_filetime(ft, 8 * 3600), "2026-12-17 18:30");
    }

    #[test]
    fn test_parse_date_ymd_exact_last_tick_and_invalid_calendar_dates() {
        let (lo1, hi1) = parse_date_ymd("2026-05-01").unwrap();
        let (lo2, _) = parse_date_ymd("2026-05-02").unwrap();
        // `hi1` must include the final 999,999,900ns of 2026-05-01 so `hi1 + 1 == lo2`.
        assert_eq!(hi1 + 1, lo2);
        assert_eq!(lo2 - lo1, SECS_PER_DAY * TICKS_PER_SEC);
        assert!(parse_date_ymd("2026-02-30").is_none());
        assert!(parse_date_ymd("2026-04-31").is_none());
    }
}
