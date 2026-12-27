//! Timestamps as stored in events: RFC 3339 in UTC with millisecond precision.

use jiff::Timestamp;
use jiff::tz::TimeZone;

fn format(time: Timestamp) -> String {
    // Civil subseconds are always non-negative, so pre-1970 timestamps truncate toward the prior second identically to chrono
    let date_time = TimeZone::UTC.to_datetime(time);
    let millis = date_time.subsec_nanosecond() / 1_000_000;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        date_time.year(),
        date_time.month(),
        date_time.day(),
        date_time.hour(),
        date_time.minute(),
        date_time.second(),
    )
}

/// The current time, formatted the way events store timestamps.
#[must_use]
pub fn now() -> String {
    format(Timestamp::now())
}

/// Parses an RFC 3339 timestamp in any offset.
#[must_use]
pub fn parse(value: &str) -> Option<Timestamp> {
    value.parse::<Timestamp>().ok()
}

/// Reformats an RFC 3339 timestamp the way events store timestamps.
#[must_use]
pub fn normalize(value: &str) -> Option<String> {
    parse(value).map(format)
}

/// Formats milliseconds since the Unix epoch the way events store timestamps.
#[must_use]
pub fn from_unix_millis(millis: i64) -> Option<String> {
    Timestamp::from_millisecond(millis).ok().map(format)
}

/// Milliseconds since the Unix epoch of an RFC 3339 timestamp, or 0 when it does not parse.
#[must_use]
pub fn unix_millis(value: &str) -> i64 {
    parse(value).map_or(0, |time| {
        time.as_second() * 1000 + i64::from(time.subsec_nanosecond().div_euclid(1_000_000))
    })
}

#[cfg(test)]
mod tests {
    use super::{from_unix_millis, normalize, unix_millis};

    #[test]
    fn timestamps_normalize_to_utc_milliseconds() {
        assert_eq!(
            normalize("2026-01-05T17:00:00.123456+08:00").as_deref(),
            Some("2026-01-05T09:00:00.123Z")
        );
        assert_eq!(
            normalize("2026-01-05T17:00:00.123999+08:00").as_deref(),
            Some("2026-01-05T09:00:00.123Z")
        );
        assert_eq!(
            normalize("1969-12-31T23:59:59.500999Z").as_deref(),
            Some("1969-12-31T23:59:59.500Z")
        );
        assert_eq!(unix_millis("1969-12-31T23:59:59.500999Z"), -500);
        assert_eq!(
            from_unix_millis(-500).as_deref(),
            Some("1969-12-31T23:59:59.500Z")
        );
        assert_eq!(
            from_unix_millis(1_787_659_200_000).as_deref(),
            Some("2026-08-25T12:00:00.000Z")
        );
        assert_eq!(unix_millis("2026-08-25T12:00:00Z"), 1_787_659_200_000);
        assert_eq!(normalize("yesterday"), None);
    }
}
