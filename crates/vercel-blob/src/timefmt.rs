//! Timestamp parsing through `time` and `httpdate`, kept behind `SystemTime`.

use std::borrow::Cow;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// Parses an RFC 3339 timestamp without exposing a date crate in the API.
pub(crate) fn parse_rfc3339(value: &str) -> Option<SystemTime> {
    // Preserve the previous parser's accepted separators; time also accepts
    // arbitrary separators, which would admit previously rejected input.
    if !matches!(value.as_bytes().get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    // SystemTime has no leap seconds. Preserve our existing convention of
    // carrying :60 into the next minute, including any fractional part.
    let mut value = Cow::Borrowed(value);
    let leap_second = value.get(17..19) == Some("60");
    if leap_second {
        value.to_mut().replace_range(17..19, "59");
    }
    let parsed = OffsetDateTime::parse(&value, &Rfc3339).ok()?;
    let secs = parsed.unix_timestamp() + i64::from(leap_second);
    // From<OffsetDateTime> can panic for an unrepresentable SystemTime.
    let base = if secs >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(secs.unsigned_abs()))?
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))?
    };
    base.checked_add(Duration::from_nanos(u64::from(parsed.nanosecond())))
}

/// Parses all three HTTP date formats, falling back to RFC 3339 as before.
pub(crate) fn parse_http_date(value: &str) -> Option<SystemTime> {
    httpdate::parse_http_date(value)
        .ok()
        .or_else(|| parse_rfc3339(value))
}

/// Serde adapter for RFC 3339 fields.
pub(crate) fn deserialize_rfc3339<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<SystemTime, D::Error> {
    let value = Cow::<'de, str>::deserialize(deserializer)?;
    parse_rfc3339(&value)
        .ok_or_else(|| serde::de::Error::custom(format!("invalid RFC 3339 timestamp: {value:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64, nanos: u32) -> SystemTime {
        UNIX_EPOCH + Duration::new(secs, nanos)
    }

    #[test]
    fn parses_rfc3339() {
        assert_eq!(
            parse_rfc3339("2024-01-15T10:30:00.000Z"),
            Some(at(1_705_314_600, 0))
        );
        assert_eq!(
            parse_rfc3339("2024-01-15T10:30:00.5Z"),
            Some(at(1_705_314_600, 500_000_000))
        );
        assert_eq!(
            parse_rfc3339("2024-01-15T12:30:00+02:00"),
            Some(at(1_705_314_600, 0))
        );
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(UNIX_EPOCH));
        assert_eq!(
            parse_rfc3339("2024-02-29T00:00:00Z"),
            Some(at(1_709_164_800, 0))
        );
        assert_eq!(
            parse_rfc3339("1969-12-31T23:59:59Z"),
            UNIX_EPOCH.checked_sub(Duration::from_secs(1))
        );
    }

    // @lat: [[tests#vercel-blob#RFC3339 parsing preserves accepted forms]]
    #[test]
    fn preserves_rfc3339_compatibility() {
        for value in [
            "2024-01-15t10:30:00z",
            "2024-01-15 10:30:00Z",
            "2024-01-15T10:00:00-00:30",
        ] {
            assert_eq!(parse_rfc3339(value), Some(at(1_705_314_600, 0)), "{value}");
        }
        assert_eq!(
            parse_rfc3339("2024-01-15T10:30:00.1234567899Z"),
            Some(at(1_705_314_600, 123_456_789))
        );
        assert_eq!(
            parse_rfc3339("1969-12-31T23:59:59.5Z"),
            UNIX_EPOCH.checked_sub(Duration::from_millis(500))
        );
        assert_eq!(
            parse_rfc3339("2016-12-31T23:59:60.5Z"),
            Some(at(1_483_228_800, 500_000_000))
        );
    }

    #[test]
    fn rejects_malformed_rfc3339() {
        for bad in [
            "",
            "2024-01-15",
            "2024-01-15T10:30:00",
            "2024-13-15T10:30:00Z",
            "2023-02-29T10:30:00Z",
            "2024-01-15T24:00:00Z",
            "2024-01-15T10:30:00.Z",
            "2024-01-15T10:30:00Zjunk",
            "2024-01-15X10:30:00Z",
            "2024-01-15T10:30:00+0200",
            "２024-01-15T10:30:00Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad:?}");
        }
    }

    // @lat: [[tests#vercel-blob#HTTP metadata accepts all date formats]]
    #[test]
    fn parses_http_dates() {
        for value in ["Sunday, 06-Nov-94 08:49:37 GMT", "Sun Nov  6 08:49:37 1994"] {
            assert_eq!(parse_http_date(value), Some(at(784_111_777, 0)), "{value}");
        }
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(at(784_111_777, 0))
        );
        assert_eq!(
            parse_http_date("2024-01-15T10:30:00Z"),
            Some(at(1_705_314_600, 0))
        );
        assert_eq!(parse_http_date("Sun, 06 Foo 1994 08:49:37 GMT"), None);
        assert_eq!(parse_http_date("yesterday"), None);
    }
}
