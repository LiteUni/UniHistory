// Agents that stamp entries with the local time of the machine they ran on and no offset, which unihistory reads and writes in the zone TZ names, or else the system's.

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

pub(crate) fn naive(timestamp: &str) -> Result<DateTime> {
    let millis = time::unix_millis(timestamp);
    Ok(zone()?.to_datetime(Timestamp::from_millisecond(millis)?))
}

// The hour daylight saving time skips names no instant and the hour it repeats names two, so their local times are refused rather than guessed.
pub(crate) fn instant(local: DateTime) -> Result<String> {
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

// kotlinx-datetime leaves the seconds out of round minutes.
pub(crate) fn parse(value: &str) -> Result<String> {
    let local = value
        .parse::<DateTime>()
        .or_else(|_| DateTime::strptime("%Y-%m-%dT%H:%M", value))
        .with_context(|| format!("reading the local time {value:?}"))?;

    instant(local)
}
