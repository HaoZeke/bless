//! Times and durations as text, in one notation for the terminal and for each archive.

use jiff::fmt::friendly::{Designator, Spacing, SpanPrinter};
use jiff::Timestamp;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The time in UTC with whole seconds, as RFC 3339 writes it: `2026-12-19T08:30:00Z`.
///
/// A time outside the calendar, which ends with the year 9999, becomes its first or last second.
pub(crate) fn rfc3339(time: SystemTime) -> String {
    let edge = if time < UNIX_EPOCH {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    };
    format!("{:.0}", Timestamp::try_from(time).unwrap_or(edge))
}

/// The duration down to the nanosecond, such as `1h 2m 3s 45ms`.
pub(crate) fn duration(duration: Duration) -> String {
    const PRINTER: SpanPrinter = SpanPrinter::new()
        .designator(Designator::HumanTime)
        .spacing(Spacing::BetweenUnits);
    PRINTER.unsigned_duration_to_string(&duration)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_has_whole_seconds_in_utc() {
        let time = UNIX_EPOCH + Duration::from_millis(1_766_133_000_999);
        assert_eq!(rfc3339(time), "2025-12-19T08:30:00Z");
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn a_time_before_1970_or_after_9999_is_still_text() {
        assert_eq!(
            rfc3339(UNIX_EPOCH - Duration::from_secs(1)),
            "1969-12-31T23:59:59Z"
        );
        let far = UNIX_EPOCH + Duration::from_secs(1 << 40);
        assert!(rfc3339(far).starts_with("9999-12-30"), "{}", rfc3339(far));
    }

    #[test]
    fn a_duration_names_its_units() {
        assert_eq!(duration(Duration::ZERO), "0s");
        assert_eq!(
            duration(Duration::new(3723, 45_006_007)),
            "1h 2m 3s 45ms 6us 7ns"
        );
    }
}
