//! Local-time conversion helpers honoring `TZ` or the system time zone.

use anyhow::{Context, Result};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use unihistory_core::time;

// TZ names the zone on every platform, and one that names none is refused rather than replaced.
fn zone() -> Result<TimeZone> {
    TimeZone::try_system()
        .context("finding the time zone of local times; set TZ to it, such as TZ=Asia/Shanghai")
}

/// Converts an RFC 3339 timestamp string into a local naive [`DateTime`].
///
/// # Errors
///
/// Returns an error if the time zone cannot be determined or the timestamp is out of range.
pub fn naive(timestamp: &str) -> Result<DateTime> {
    let millis = time::unix_millis(timestamp);
    Ok(zone()?.to_datetime(Timestamp::from_millisecond(millis)?))
}

/// Converts an unambiguous local naive [`DateTime`] into a normalized UTC RFC 3339 string.
///
/// # Errors
///
/// Returns an error if the time zone cannot be determined, `local` is ambiguous or nonexistent due to DST, or the result is out of range.
pub fn instant(local: DateTime) -> Result<String> {
    let instant = zone()?
        .to_ambiguous_timestamp(local)
        .unambiguous()
        .with_context(|| {
            format!(
                "the local time {local} names no single instant; set TZ to the fixed offset it was recorded at"
            )
        })?;

    time::from_unix_millis(instant.as_millisecond())
        .with_context(|| format!("local time {local} is outside the supported timestamp range"))
}

/// Parses a local naive timestamp string (with or without seconds) into a normalized UTC RFC 3339 string.
///
/// # Errors
///
/// Returns an error if `value` does not parse or cannot be mapped unambiguously to an instant.
pub fn parse(value: &str) -> Result<String> {
    let local = value
        .parse::<DateTime>()
        .or_else(|_| DateTime::strptime("%Y-%m-%dT%H:%M", value))
        .with_context(|| format!("reading the local time {value:?}"))?;

    instant(local)
}
