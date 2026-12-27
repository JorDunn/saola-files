//! Formatting helpers for byte counts and
//! timestamps — shared by `ui::dirview::list`'s size/date columns and
//! `ui::dialogs::properties`'s size/modified rows, so both surfaces render
//! the same "12.3 MB" / "2026-08-10 09:41" text for the same underlying
//! data rather than drifting into two near-identical formatters.
//!
//! Promoted from `ui::dirview::list`, where this stage's properties dialog
//! became the second consumer — see that module's `size_text`/`date_text`
//! for the one place a `FileEntry`'s absence-vs-presence (a directory has
//! no meaningful size in the list view; a `None` `modified` renders blank)
//! is still decided locally, since that's row-shape policy, not formatting.

use std::sync::OnceLock;
use std::time::SystemTime;

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;

use crate::tr;

/// `bytes` -> a human-scaled string ("512 B", "3.0 MB", …), one decimal
/// place from KB up, whole bytes below 1024 — not locale-aware, not
/// configurable (binary MiB/KiB-style 1024 steps, labeled with the
/// familiar "KB"/"MB" the style guide's mockups use, not the pedantically
/// correct "KiB"/"MiB").
pub fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        return tr!("size-bytes", size = bytes.to_string());
    }
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0usize;
    // Kilobytes, megabytes, gigabytes, terabytes: nothing above the last.
    while size >= 1024.0 && unit < 3 {
        size /= 1024.0;
        unit += 1;
    }
    // The number goes in as text, so Fluent does not reformat it.
    let size = format!("{size:.1}");
    match unit {
        0 => tr!("size-kilobytes", size = size),
        1 => tr!("size-megabytes", size = size),
        2 => tr!("size-gigabytes", size = size),
        _ => tr!("size-terabytes", size = size),
    }
}

/// The system's time zone, read on first use and kept for the life of the
/// process (so not per row). Daylight saving still applies per time: the zone
/// holds its rules, not one offset.
pub fn local_zone() -> &'static TimeZone {
    static ZONE: OnceLock<TimeZone> = OnceLock::new();
    ZONE.get_or_init(|| zone_or_utc(TimeZone::try_system()))
}

/// UTC when the system's zone is missing or cannot be read.
fn zone_or_utc(zone: Result<TimeZone, jiff::Error>) -> TimeZone {
    zone.unwrap_or_else(|err| {
        eprintln!("skidbladnir: couldn't read the time zone, showing times in UTC: {err}");
        TimeZone::UTC
    })
}

/// A file time as "YYYY-MM-DD HH:MM" in local time, for list rows and the
/// properties dialog. Sorting must use the `SystemTime`, never this text:
/// local clock times repeat when daylight saving ends.
pub fn format_system_time(time: SystemTime) -> String {
    format_time_in(time, local_zone())
}

/// [`format_system_time`] in a given zone. Blank for a time outside the years
/// the calendar covers.
pub fn format_time_in(time: SystemTime, zone: &TimeZone) -> String {
    match Timestamp::try_from(time) {
        Ok(timestamp) => minutes_text(zone.to_datetime(timestamp)),
        Err(_) => String::new(),
    }
}

/// A trash record's `DeletionDate` in the same shape as a list date. The value
/// is already local time, so no zone is applied. Text that is not a date is
/// returned as written.
pub fn format_record_date(raw: &str) -> String {
    match raw.parse::<DateTime>() {
        Ok(datetime) => minutes_text(datetime),
        Err(_) => raw.to_owned(),
    }
}

fn minutes_text(datetime: DateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        datetime.year(),
        datetime.month(),
        datetime.day(),
        datetime.hour(),
        datetime.minute()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_size_scales_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1024 * 1024 * 3), "3.0 MB");
    }

    #[test]
    fn format_system_time_renders_year_month_day_hour_minute() {
        // 2000-01-01 00:00:00 UTC is `10_957` days after the epoch.
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(10_957 * 86_400);
        assert_eq!(format_time_in(time, &TimeZone::UTC), "2000-01-01 00:00");
    }

    /// US Eastern, spelled as a rule so the test needs no zone database.
    fn eastern() -> TimeZone {
        TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap()
    }

    fn at(utc: &str) -> SystemTime {
        utc.parse::<jiff::Timestamp>().unwrap().try_into().unwrap()
    }

    fn eastern_text(utc: &str) -> String {
        format_time_in(at(utc), &eastern())
    }

    #[test]
    fn times_are_shown_in_the_zone_given_winter_and_summer() {
        assert_eq!(eastern_text("2026-12-26T22:30:00Z"), "2026-12-26 17:30");
        assert_eq!(eastern_text("2026-07-01T22:30:00Z"), "2026-07-01 18:30");
        // The date itself moves back across midnight.
        assert_eq!(eastern_text("2026-01-01T03:00:00Z"), "2025-12-31 22:00");
    }

    #[test]
    fn the_clock_jumps_over_the_skipped_hour() {
        assert_eq!(eastern_text("2026-03-08T06:59:59Z"), "2026-03-08 01:59");
        assert_eq!(eastern_text("2026-03-08T07:00:00Z"), "2026-03-08 03:00");
    }

    #[test]
    fn both_passes_through_the_repeated_hour_show_the_wall_clock() {
        assert_eq!(eastern_text("2026-11-01T05:30:00Z"), "2026-11-01 01:30");
        assert_eq!(eastern_text("2026-11-01T06:30:00Z"), "2026-11-01 01:30");
        assert_eq!(eastern_text("2026-11-01T07:00:00Z"), "2026-11-01 02:00");
    }

    #[test]
    fn a_missing_or_unreadable_zone_falls_back_to_utc() {
        let broken = TimeZone::try_system_with_tz_env(Some(b"No/Such_Zone"));
        assert!(broken.is_err());
        assert_eq!(zone_or_utc(broken), TimeZone::UTC);
    }

    #[test]
    fn a_trash_record_date_is_shown_like_a_list_date() {
        assert_eq!(
            format_record_date("2026-12-27T01:44:48"),
            "2026-12-27 01:44"
        );
        // Already local: another program's time in the skipped hour is not moved.
        assert_eq!(
            format_record_date("2026-03-08T02:30:00"),
            "2026-03-08 02:30"
        );
    }

    #[test]
    fn a_record_date_that_cannot_be_read_is_shown_as_written() {
        assert_eq!(format_record_date("last Tuesday"), "last Tuesday");
        assert_eq!(format_record_date(""), "");
    }
}
