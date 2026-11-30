//! Wall-clock formatting, in UTC: the few shapes Mirage prints, on top of
//! `SystemTime`. No time zone database and no dependency.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Whole seconds from `earlier` to `later`, 0 if the clock went backwards.
pub fn secs_between(earlier: SystemTime, later: SystemTime) -> u64 {
    later
        .duration_since(earlier)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// The UTC civil date and time of `t`: (year, month, day, hour, minute, second).
fn civil(t: SystemTime) -> (i64, u32, u32, u32, u32, u32) {
    let secs = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since 1970-01-01 to a Gregorian date (Howard Hinnant's
    // `civil_from_days`, exact over the whole proleptic calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (hour, minute, second) = (rem / 3_600, rem % 3_600 / 60, rem % 60);
    (year, month, day, hour as u32, minute as u32, second as u32)
}

/// `14:05:09`
pub fn hms(t: SystemTime) -> String {
    let (_, _, _, h, m, s) = civil(t);
    format!("{h:02}:{m:02}:{s:02}")
}

/// `2026-11-30T14:05:09Z` (RFC 3339)
pub fn rfc3339(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(t);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// `20261130-140509`, for file names.
pub fn compact(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(t);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn known_instants() {
        assert_eq!(rfc3339(at(0)), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(at(951_782_400)), "2000-02-29T00:00:00Z"); // leap day
        assert_eq!(rfc3339(at(1_764_504_000)), "2025-11-30T12:00:00Z");
        assert_eq!(rfc3339(at(4_102_444_799)), "2099-12-31T23:59:59Z");
        assert_eq!(hms(at(1_764_504_309)), "12:05:09");
        assert_eq!(compact(at(1_764_504_309)), "20251130-120509");
    }

    #[test]
    fn every_day_follows_the_previous_one() {
        // Walk 400 years day by day: dates strictly increase, months and days
        // stay in range, and the year has 365 or 366 days.
        let mut prev = civil(at(0));
        let mut days_in_year = 1;
        for day in 1..(400 * 366) {
            let cur = civil(at(day * 86_400));
            assert!((cur.0, cur.1, cur.2) > (prev.0, prev.1, prev.2), "{cur:?}");
            assert!((1..=12).contains(&cur.1) && (1..=31).contains(&cur.2));
            if cur.0 != prev.0 {
                assert!(days_in_year == 365 || days_in_year == 366, "{prev:?}");
                days_in_year = 0;
            }
            days_in_year += 1;
            prev = cur;
        }
    }

    #[test]
    fn before_the_epoch_and_backwards_clocks() {
        let before = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(rfc3339(before), "1969-12-31T23:59:59Z");
        assert_eq!(secs_between(at(10), at(4)), 0);
        assert_eq!(secs_between(at(4), at(10)), 6);
    }
}
