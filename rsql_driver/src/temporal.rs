//! Checked conversions for drivers that bind Jiff values through Chrono.

use crate::{Error, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use jiff::{Timestamp, civil};

fn checked<T>(value: Option<T>, input: impl std::fmt::Display) -> Result<T> {
    value.ok_or_else(|| Error::conversion(format!("temporal value out of range: {input}")))
}

/// Converts a civil date without applying a time zone.
///
/// # Errors
/// Returns a conversion error for a date outside Chrono's calendar.
pub fn date(value: civil::Date) -> Result<NaiveDate> {
    checked(
        NaiveDate::from_ymd_opt(
            i32::from(value.year()),
            u32::try_from(value.month())?,
            u32::try_from(value.day())?,
        ),
        value,
    )
}

/// Converts a civil time with nanosecond precision.
///
/// # Errors
/// Returns a conversion error for an invalid time.
pub fn time(value: civil::Time) -> Result<NaiveTime> {
    checked(
        NaiveTime::from_hms_nano_opt(
            u32::try_from(value.hour())?,
            u32::try_from(value.minute())?,
            u32::try_from(value.second())?,
            u32::try_from(value.subsec_nanosecond())?,
        ),
        value,
    )
}

/// Converts a civil date and time without applying a time zone.
///
/// # Errors
/// Returns a conversion error if either component is invalid.
pub fn datetime(value: civil::DateTime) -> Result<NaiveDateTime> {
    Ok(NaiveDateTime::new(date(value.date())?, time(value.time())?))
}

/// Converts a signed nanosecond count since the Unix epoch into a UTC timestamp.
///
/// # Errors
/// Returns a conversion error outside Chrono's supported range.
fn from_unix_nanos(nanos: i128) -> Result<DateTime<Utc>> {
    const PER_SECOND: i128 = 1_000_000_000;
    // Chrono expects a nonnegative fraction even for instants before 1970.
    let seconds = i64::try_from(nanos.div_euclid(PER_SECOND))?;
    let fraction = u32::try_from(nanos.rem_euclid(PER_SECOND))?;
    checked(DateTime::from_timestamp(seconds, fraction), nanos)
}

/// Converts an instant to UTC, preserving fractional seconds before the Unix epoch.
///
/// # Errors
/// Returns a conversion error outside Chrono's supported range.
pub fn timestamp(value: Timestamp) -> Result<DateTime<Utc>> {
    from_unix_nanos(value.as_nanosecond())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_signed_subsecond_timestamps() -> Result<()> {
        for nanos in [-1_234_567_890i64, -1, 0, 1, 1_234_567_890] {
            let instant = Timestamp::from_nanosecond(i128::from(nanos))?;
            assert_eq!(timestamp(instant)?.timestamp_nanos_opt(), Some(nanos));
        }
        assert!(from_unix_nanos(i128::from(i64::MAX) * 1_000_000_000).is_err());
        assert!(from_unix_nanos(i128::MAX).is_err());
        Ok(())
    }
}
