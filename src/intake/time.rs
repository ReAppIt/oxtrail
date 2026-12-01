//! Event timestamps and client clock-skew correction (docs/compat/intake.md §1 and §2).

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;

/// Timestamps further ahead of the receive time than this are replaced by the receive time.
const MAX_FUTURE_MS: i64 = 23 * 60 * 60 * 1_000;

/// Parses RFC 3339 strictly, as Capture V1 does. Returns Unix milliseconds.
pub fn parse_strict(text: &str) -> Option<i64> {
    text.parse::<Timestamp>()
        .ok()
        .map(|timestamp| timestamp.as_millisecond())
}

/// Parses leniently, as legacy capture does: RFC 3339, `+HH` offsets, or no offset (UTC).
pub fn parse_lenient(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Some(ms) = parse_strict(text) {
        return Some(ms);
    }
    // `2026-12-01T10:00:00+02` → `2026-12-01T10:00:00+02:00`.
    let bytes = text.as_bytes();
    if bytes.len() > 3
        && matches!(bytes[bytes.len() - 3], b'+' | b'-')
        && let Some(ms) = parse_strict(&format!("{text}:00"))
    {
        return Some(ms);
    }
    let naive = text.replace(' ', "T");
    let datetime = naive.parse::<DateTime>().ok()?;
    TimeZone::UTC
        .to_timestamp(datetime)
        .ok()
        .map(|timestamp| timestamp.as_millisecond())
}

/// Shifts a client timestamp by how far the client's clock was off when it sent the request:
/// `timestamp - (client_sent_at - received_at)`. Without `client_sent_at` the timestamp is kept.
pub fn correct_skew(timestamp_ms: i64, client_sent_at_ms: Option<i64>, received_at_ms: i64) -> i64 {
    let corrected = match client_sent_at_ms {
        Some(sent_at) => timestamp_ms - (sent_at - received_at_ms),
        None => timestamp_ms,
    };
    if corrected - received_at_ms > MAX_FUTURE_MS {
        received_at_ms
    } else {
        corrected
    }
}

/// The range of chrono's `DateTime<Utc>`, which PostHog's capture computes `offset` in.
const OFFSET_RANGE_MS: std::ops::RangeInclusive<i64> =
    -8_334_632_851_200_000..=8_210_298_412_799_999;

/// `received_at - offset`, clamped as other timestamps are; `None` (ignored, as PostHog does) when
/// it falls outside the range PostHog can compute it in.
pub fn from_offset(received_at_ms: i64, offset_ms: i64) -> Option<i64> {
    let at = received_at_ms
        .checked_sub(offset_ms)
        .filter(|at| OFFSET_RANGE_MS.contains(at))?;
    Some(if at - received_at_ms > MAX_FUTURE_MS {
        received_at_ms
    } else {
        at
    })
}

/// Unix milliseconds as RFC 3339, for messages and tests.
pub fn format_ms(ms: i64) -> String {
    Timestamp::from_millisecond(ms)
        .map(|timestamp| timestamp.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_764_583_200_000; // 2025-12-01T10:00:00Z

    #[test]
    fn strict_and_lenient_parsing() {
        assert_eq!(parse_strict("2025-12-01T10:00:00Z"), Some(NOW));
        assert_eq!(parse_strict("2025-12-01T10:00:00"), None);
        assert_eq!(parse_lenient("2025-12-01T10:00:00"), Some(NOW));
        assert_eq!(parse_lenient("2025-12-01 10:00:00"), Some(NOW));
        assert_eq!(parse_lenient("2025-12-01T12:00:00+02"), Some(NOW));
        assert_eq!(parse_lenient("yesterday"), None);
    }

    #[test]
    fn skew_is_removed() {
        // The client clock runs 5 s fast: it says it sent at 10:00:05 when we received at 10:00:00.
        assert_eq!(
            correct_skew(NOW + 3_000, Some(NOW + 5_000), NOW),
            NOW - 2_000
        );
        assert_eq!(correct_skew(NOW - 1_000, None, NOW), NOW - 1_000);
    }

    #[test]
    fn far_future_becomes_receive_time() {
        assert_eq!(correct_skew(NOW + 24 * 3_600_000, None, NOW), NOW);
    }
}
