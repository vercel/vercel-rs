//! JavaScript semantics the evaluation engine depends on: strict equality,
//! relational comparison with coercion, `ToNumber`, `Number#toString`,
//! case folding and `new Date(string)` for ISO dates.
//!
//! Datafiles are produced for, and evaluated by, a JavaScript engine in
//! `@vercel/flags-core`; these helpers make the Rust engine decide the same
//! way.

use std::borrow::Cow;
use std::cmp::Ordering;

use serde_json::Value;

/// A JavaScript value read from entities: `None` is `undefined`.
pub(crate) type JsValue<'a> = Option<Cow<'a, Value>>;

/// JavaScript truthiness of a JSON value.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `a === b`. Arrays and objects are compared by reference in JavaScript;
/// values from entities and from a datafile are never the same reference.
pub(crate) fn strict_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Null), Some(Value::Null)) => true,
        (Some(Value::Bool(a)), Some(Value::Bool(b))) => a == b,
        (Some(Value::Number(a)), Some(Value::Number(b))) => a.as_f64() == b.as_f64(),
        (Some(Value::String(a)), Some(Value::String(b))) => a == b,
        _ => false,
    }
}

/// `array.includes(value)` (SameValueZero, which equals `===` for JSON).
pub(crate) fn includes(array: &[Value], value: Option<&Value>) -> bool {
    value.is_some() && array.iter().any(|item| strict_eq(Some(item), value))
}

/// The result of `ToPrimitive(value, number)`.
enum Primitive<'a> {
    Str(Cow<'a, str>),
    Num(f64),
}

fn to_primitive(value: &Value) -> Primitive<'_> {
    match value {
        Value::Null => Primitive::Num(0.0),
        Value::Bool(b) => Primitive::Num(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => Primitive::Num(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => Primitive::Str(Cow::Borrowed(s)),
        Value::Array(_) | Value::Object(_) => Primitive::Str(Cow::Owned(to_js_string(value))),
    }
}

/// The abstract relational comparison behind `<`, `>`, `<=` and `>=`:
/// two strings compare by UTF-16 code units, anything else numerically after
/// `ToNumber`. `None` when either side is `NaN`.
pub(crate) fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    match (to_primitive(a), to_primitive(b)) {
        (Primitive::Str(a), Primitive::Str(b)) => Some(a.encode_utf16().cmp(b.encode_utf16())),
        (a, b) => {
            let number = |p: Primitive<'_>| match p {
                Primitive::Num(n) => n,
                Primitive::Str(s) => string_to_number(&s),
            };
            number(a).partial_cmp(&number(b))
        }
    }
}

/// JavaScript whitespace and line terminators, as trimmed by `ToNumber`.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `ToNumber` applied to a string (`StringToNumber`).
pub(crate) fn string_to_number(s: &str) -> f64 {
    let s = s.trim_matches(is_js_whitespace);
    if s.is_empty() {
        return 0.0;
    }
    let radix = |prefix: [&str; 2], radix: u32| {
        prefix
            .iter()
            .find_map(|p| s.strip_prefix(p))
            .map(|digits| parse_radix(digits, radix))
    };
    if let Some(n) = radix(["0x", "0X"], 16)
        .or_else(|| radix(["0o", "0O"], 8))
        .or_else(|| radix(["0b", "0B"], 2))
    {
        return n;
    }
    let (sign, body) = match s.as_bytes().first() {
        Some(b'-') => (-1.0, s.get(1..).unwrap_or_default()),
        Some(b'+') => (1.0, s.get(1..).unwrap_or_default()),
        _ => (1.0, s),
    };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    if !is_decimal_literal(body) {
        return f64::NAN;
    }
    body.parse::<f64>().map_or(f64::NAN, |n| sign * n)
}

fn parse_radix(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    let mut value = 0.0f64;
    for c in digits.chars() {
        let Some(d) = c.to_digit(radix) else {
            return f64::NAN;
        };
        value = value * f64::from(radix) + f64::from(d);
    }
    value
}

/// `StrUnsignedDecimalLiteral`: digits with an optional fraction and exponent;
/// at least one digit before or after the point.
fn is_decimal_literal(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    let digits = |i: &mut usize| {
        let start = *i;
        while bytes.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        *i - start
    };
    let int = digits(&mut i);
    let mut frac = 0;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        frac = digits(&mut i);
    }
    if int + frac == 0 {
        return false;
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == bytes.len()
}

/// `ToString(value)`, used where JavaScript coerces arrays and objects.
pub(crate) fn to_js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        // `Array.prototype.join(",")`: `null` and `undefined` become empty.
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => to_js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `Number.prototype.toString()` (radix 10): the shortest round-trip digits,
/// laid out as ECMAScript's `Number::toString` specifies.
pub(crate) fn number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_owned();
    }
    if n == 0.0 {
        return "0".to_owned();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let sign = if n < 0.0 { "-" } else { "" };
    // `{:e}` gives the shortest round-trip digits as `d.ddde<exp>`.
    let formatted = format!("{:e}", n.abs());
    let (mantissa, exponent) = formatted.split_once('e').unwrap_or((&formatted, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = digits.len() as i64;
    // n = 0.digits × 10^point
    let point = exponent.parse::<i64>().unwrap_or(0) + 1;
    let body = if k <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - k) as usize))
    } else if 0 < point && point <= 21 {
        let (int, frac) = digits.split_at(point as usize);
        format!("{int}.{frac}")
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let exp = point - 1;
        let sign = if exp < 0 { '-' } else { '+' };
        let (first, rest) = digits.split_at(1);
        let rest = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        format!("{first}{rest}e{sign}{}", exp.abs())
    };
    format!("{sign}{body}")
}

/// `lower()` from `@vercel/flags-core`: lower-cases strings, and the
/// strings inside (nested) arrays; anything else is unchanged.
pub(crate) fn lower<'a>(value: JsValue<'a>) -> JsValue<'a> {
    let value = value?;
    match value.as_ref() {
        Value::String(s) => Some(Cow::Owned(Value::String(s.to_lowercase()))),
        Value::Array(items) => Some(Cow::Owned(Value::Array(
            items
                .iter()
                .map(|item| {
                    lower(Some(Cow::Borrowed(item)))
                        .map(Cow::into_owned)
                        .unwrap_or(Value::Null)
                })
                .collect(),
        ))),
        _ => Some(value),
    }
}

/// The length of a string in UTF-16 code units (`string.length`).
pub(crate) fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Milliseconds since the epoch for `new Date(string).getTime()`, for the
/// ISO 8601 forms Vercel Flags writes and accepts. `None` where JavaScript
/// returns `NaN`, and for formats other than ISO 8601 (a documented
/// deviation: V8 also guesses at free-form dates). A date-time without an
/// offset is read as UTC, the time zone of Vercel Functions.
pub(crate) fn parse_date(s: &str) -> Option<f64> {
    let s = s.trim();
    let bytes = s.as_bytes();
    let mut i = 0;
    let num = |i: &mut usize, len: usize| -> Option<i64> {
        let part = s.get(*i..*i + len)?;
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *i += len;
        part.parse().ok()
    };
    // Year: YYYY, or ±YYYYYY.
    let year = match bytes.first() {
        Some(b'+' | b'-') => {
            let negative = bytes.first() == Some(&b'-');
            i += 1;
            let y = num(&mut i, 6)?;
            if negative && y == 0 {
                return None;
            }
            if negative { -y } else { y }
        }
        _ => num(&mut i, 4)?,
    };
    let mut month = 1;
    let mut day = 1;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
        month = num(&mut i, 2)?;
        if bytes.get(i) == Some(&b'-') {
            i += 1;
            day = num(&mut i, 2)?;
        }
    }
    // V8 accepts any day up to 31 and rolls it over (`2023-02-30` is
    // March 2nd).
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (mut hour, mut minute, mut second, mut millis) = (0, 0, 0, 0.0);
    let mut offset_minutes = 0;
    if matches!(bytes.get(i), Some(b'T' | b't' | b' ')) {
        i += 1;
        hour = num(&mut i, 2)?;
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        minute = num(&mut i, 2)?;
        if bytes.get(i) == Some(&b':') {
            i += 1;
            second = num(&mut i, 2)?;
            if bytes.get(i) == Some(&b'.') {
                i += 1;
                let start = i;
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                let fraction = s.get(start..i)?;
                if fraction.is_empty() {
                    return None;
                }
                // JavaScript keeps millisecond precision.
                let ms: String = fraction.chars().chain("000".chars()).take(3).collect();
                millis = ms.parse::<f64>().ok()?;
            }
        }
        if hour > 24
            || minute > 59
            || second > 59
            || (hour == 24 && (minute, second, millis) != (0, 0, 0.0))
        {
            return None;
        }
        match bytes.get(i) {
            Some(b'Z' | b'z') => i += 1,
            Some(sign @ (b'+' | b'-')) => {
                let sign = if *sign == b'-' { -1 } else { 1 };
                i += 1;
                let h = num(&mut i, 2)?;
                if bytes.get(i) == Some(&b':') {
                    i += 1;
                }
                let m = num(&mut i, 2)?;
                if h > 23 || m > 59 {
                    return None;
                }
                offset_minutes = sign * (h * 60 + m);
            }
            _ => {}
        }
    }
    if i != bytes.len() {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_minutes * 60;
    let time = seconds as f64 * 1000.0 + millis;
    // TimeClip: JavaScript dates span ±100 000 000 days from the epoch.
    (time.abs() <= 8.64e15).then_some(time)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strict_equality_follows_javascript() {
        assert!(strict_eq(Some(&json!(1)), Some(&json!(1.0))));
        assert!(!strict_eq(Some(&json!("1")), Some(&json!(1))));
        assert!(!strict_eq(Some(&json!([1])), Some(&json!([1]))));
        assert!(!strict_eq(None, Some(&json!(null))));
        assert!(strict_eq(None, None));
    }

    #[test]
    fn relational_comparison_coerces_like_javascript() {
        // Numbers numerically, strings by code units.
        assert_eq!(compare(&json!(10), &json!(9)), Some(Ordering::Greater));
        assert_eq!(compare(&json!("10"), &json!("9")), Some(Ordering::Less));
        // Mixed types go through ToNumber.
        assert_eq!(compare(&json!("10"), &json!(9)), Some(Ordering::Greater));
        assert_eq!(compare(&json!(true), &json!(0)), Some(Ordering::Greater));
        assert_eq!(compare(&json!("abc"), &json!(1)), None);
        assert_eq!(compare(&json!([5]), &json!(4)), Some(Ordering::Greater));
        // UTF-16 order differs from code point order above the BMP.
        assert_eq!(
            compare(&json!("\u{ff61}"), &json!("\u{1f600}")),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn string_to_number_matches_javascript() {
        assert_eq!(string_to_number("  42  "), 42.0);
        assert_eq!(string_to_number(""), 0.0);
        assert_eq!(string_to_number("0x1F"), 31.0);
        assert_eq!(string_to_number("-Infinity"), f64::NEG_INFINITY);
        assert_eq!(string_to_number(".5"), 0.5);
        assert_eq!(string_to_number("1e3"), 1000.0);
        for nan in ["abc", "1,2", "inf", "NaN", "1e", "-0x10", "."] {
            assert!(string_to_number(nan).is_nan(), "{nan}");
        }
    }

    #[test]
    fn number_to_string_matches_javascript() {
        for (n, s) in [
            (1.0, "1"),
            (-1.5, "-1.5"),
            (0.1, "0.1"),
            (1e21, "1e+21"),
            (123_456_789_012_345_680_000.0, "123456789012345680000"),
            (1e-7, "1e-7"),
            (0.000_001, "0.000001"),
            (1.5e-7, "1.5e-7"),
            (f64::NAN, "NaN"),
        ] {
            assert_eq!(number_to_string(n), s, "{n}");
        }
    }

    #[test]
    fn lower_cases_strings_and_arrays() {
        let lowered = lower(Some(Cow::Owned(json!(["A", 1, ["B"]])))).unwrap();
        assert_eq!(lowered.into_owned(), json!(["a", 1, ["b"]]));
        assert_eq!(lower(None), None);
    }

    #[test]
    fn parses_iso_dates() {
        assert_eq!(parse_date("1970-01-01T00:00:00.000Z"), Some(0.0));
        assert_eq!(parse_date("1970-01-02"), Some(86_400_000.0));
        assert_eq!(
            parse_date("2024-02-29T12:30:00+02:00"),
            Some(1_709_202_600_000.0)
        );
        assert_eq!(parse_date("2024-02-29T10:30:00"), Some(1_709_202_600_000.0));
        assert_eq!(
            parse_date("2024-02-29T10:30:00.5Z"),
            Some(1_709_202_600_500.0)
        );
        assert_eq!(parse_date("+002024-02-29"), parse_date("2024-02-29"));
        // V8 rolls days past the month's end over, up to 31 (values from Node).
        assert_eq!(parse_date("2023-02-29"), Some(1_677_628_800_000.0));
        assert_eq!(parse_date("2023-02-31"), Some(1_677_801_600_000.0));
        assert_eq!(
            parse_date("2023-04-31T00:00:00.000Z"),
            Some(1_682_899_200_000.0)
        );
        // TimeClip bounds.
        assert_eq!(parse_date("+275760-09-13T00:00:00Z"), Some(8.64e15));
        assert_eq!(parse_date("-271821-04-20T00:00:00Z"), Some(-8.64e15));
        for invalid in [
            "+275760-09-13T00:00:00.001Z",
            "-271821-04-19T23:59:59Z",
            "2023-02-32",
            "2023-02-00",
            "2024-13-01",
            "March 7, 2024",
            "2024-01-01T25:00",
            "",
        ] {
            assert_eq!(parse_date(invalid), None, "{invalid}");
        }
    }
}
