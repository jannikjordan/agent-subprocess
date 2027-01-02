//! UTC timestamps for rate limit resets, formatted like Python's
//! `datetime.isoformat()` for an aware UTC value, and the optional timer.

use serde_json::Value;
use tokio::time::{Instant, sleep_until};

const MIN_SECONDS: i64 = -62_135_596_800; // 0001-01-01T00:00:00Z
const MAX_SECONDS: i64 = 253_402_300_799; // 9999-12-31T23:59:59Z

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// Wait until `deadline`. Without one it never fires.
pub(crate) async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The time now as RFC 3339 UTC with `Z`, as JavaScript writes one.
pub(crate) fn now_utc() -> Option<String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?;
    let seconds = i64::try_from(now.as_secs()).ok()?;
    let text = format(seconds, now.subsec_millis() * 1000)?;
    Some(text.replace("+00:00", "Z"))
}

/// Format seconds and microseconds since the epoch as RFC 3339 UTC.
fn format(seconds: i64, micros: u32) -> Option<String> {
    if !(MIN_SECONDS..=MAX_SECONDS).contains(&seconds) {
        return None;
    }
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let clock = seconds.rem_euclid(86_400);
    let mut text = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        clock / 3600,
        clock % 3600 / 60,
        clock % 60
    );
    if micros > 0 {
        text.push_str(&format!(".{micros:06}"));
    }
    text.push_str("+00:00");
    Some(text)
}

/// A non-negative integer count of seconds since the epoch.
pub fn from_timestamp(value: &Value) -> Option<String> {
    let seconds = i64::try_from(value.as_u64()?).ok()?;
    format(seconds, 0)
}

fn digits(text: &str) -> Option<i64> {
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// Split `HH[:MM[:SS[.f]]]` or the compact form into hours, minutes,
/// seconds and microseconds, without range checks.
fn clock_fields(text: &str) -> Option<([i64; 3], u32)> {
    let (main, fraction) = match text.find(['.', ',']) {
        Some(index) => (&text[..index], Some(&text[index + 1..])),
        None => (text, None),
    };
    let parts: Vec<&str> = if main.contains(':') {
        main.split(':').collect()
    } else {
        main.as_bytes()
            .chunks(2)
            .map(|chunk| std::str::from_utf8(chunk).unwrap_or(""))
            .collect()
    };
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|part| part.len() != 2) {
        return None;
    }
    let hour = digits(parts[0])?;
    let minute = parts.get(1).map_or(Some(0), |part| digits(part))?;
    let second = parts.get(2).map_or(Some(0), |part| digits(part))?;
    let micros = match fraction {
        Some(fraction) => {
            if parts.len() != 3
                || fraction.is_empty()
                || !fraction.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let six: String = fraction.chars().chain("000000".chars()).take(6).collect();
            six.parse().ok()?
        }
        None => 0,
    };
    Some(([hour, minute, second], micros))
}

/// Seconds and microseconds of a time of day.
fn parse_clock(text: &str) -> Option<(i64, u32)> {
    let ([hour, minute, second], micros) = clock_fields(text)?;
    (hour <= 23 && minute <= 59 && second <= 59)
        .then_some((hour * 3600 + minute * 60 + second, micros))
}

const MICROS: i64 = 1_000_000;

/// Parse a UTC offset in microseconds: `Z` or `±HH[[:]MM[[:]SS[.f]]]`.
/// Like Python's `fromisoformat`, the fields have no ranges of their own;
/// only the whole offset must stay within a day.
fn parse_offset(text: &str) -> Option<i64> {
    if text == "Z" || text == "z" {
        return Some(0);
    }
    let sign = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let ([hour, minute, second], micros) = clock_fields(&text[1..])?;
    let offset = (hour * 3600 + minute * 60 + second) * MICROS + i64::from(micros);
    (offset < 86_400 * MICROS).then_some(sign * offset)
}

/// The ISO weekday of a day count since the epoch, Monday being 1.
fn iso_weekday(days: i64) -> i64 {
    // 1970-01-01 was a Thursday.
    (days + 3).rem_euclid(7) + 1
}

/// Days since the epoch of an ISO week date. Week 53 exists only in years
/// that start on a Thursday, or on a Wednesday in a leap year.
fn days_from_week(year: i64, week: i64, weekday: i64) -> Option<i64> {
    let first = days_from_civil(year, 1, 1);
    let long_year = match iso_weekday(first) {
        4 => true,
        3 => days_in_month(year, 2) == 29,
        _ => false,
    };
    let last_week = if long_year { 53 } else { 52 };
    if !(1..=last_week).contains(&week) || !(1..=7).contains(&weekday) {
        return None;
    }
    let january_4 = first + 3;
    let week_1 = january_4 - (iso_weekday(january_4) - 1);
    Some(week_1 + (week - 1) * 7 + weekday - 1)
}

/// Parse the date at the start of `text`: `YYYY-MM-DD`, `YYYYMMDD`,
/// `YYYY-Www[-D]` or `YYYYWww[D]`. Returns days since the epoch and the
/// rest of the text.
fn parse_date(text: &str) -> Option<(i64, &str)> {
    let year = digits(text.get(..4)?)?;
    if year < 1 {
        return None;
    }
    let dashed = text.as_bytes().get(4) == Some(&b'-');
    let date = &text[4 + usize::from(dashed)..];
    if let Some(week_date) = date.strip_prefix('W') {
        let week = digits(week_date.get(..2)?)?;
        let rest = &week_date[2..];
        let day = if dashed {
            rest.strip_prefix('-')
        } else {
            Some(rest)
        }
        .and_then(|rest| Some((digits(rest.get(..1)?)?, &rest[1..])));
        let (weekday, rest) = day.unwrap_or((1, rest));
        let days = days_from_week(year, week, weekday)?;
        // A week date can fall in the year before or after; Python has no
        // dates outside years 1 to 9999.
        return (1..=9999)
            .contains(&civil_from_days(days).0)
            .then_some((days, rest));
    }
    let (month, day, rest) = if dashed {
        (date.get(..2)?, date.get(3..5)?, date.get(5..)?)
    } else {
        (date.get(..2)?, date.get(2..4)?, date.get(4..)?)
    };
    if dashed && date.as_bytes()[2] != b'-' {
        return None;
    }
    let (month, day) = (digits(month)?, digits(day)?);
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    Some((days_from_civil(year, month, day), rest))
}

/// An ISO 8601 date and time with an offset, converted to UTC.
/// A value without an offset is rejected, as the reference package does.
pub fn from_iso(value: &Value) -> Option<String> {
    let utc = from_iso_micros(value)?;
    format(
        utc.div_euclid(MICROS),
        u32::try_from(utc.rem_euclid(MICROS)).ok()?,
    )
}

pub(crate) fn from_iso_micros(value: &Value) -> Option<i64> {
    let text = value.as_str()?;
    if !text.is_ascii() {
        return None;
    }
    let (days, rest) = parse_date(text)?;
    let separator = rest.as_bytes().first()?;
    if !matches!(separator, b'T' | b't' | b' ') {
        return None;
    }
    let time = &rest[1..];
    let split = time.find(['Z', 'z', '+', '-'])?;
    let (clock, offset) = time.split_at(split);
    let (seconds, micros) = parse_clock(clock)?;
    let local = (days * 86_400 + seconds) * MICROS + i64::from(micros);
    let utc = local.checked_sub(parse_offset(offset)?)?;
    (MIN_SECONDS..=MAX_SECONDS).contains(&utc.div_euclid(MICROS)).then_some(utc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timestamps_format_like_python() {
        assert_eq!(
            from_timestamp(&json!(1_730_947_200)).as_deref(),
            Some("2024-11-07T02:40:00+00:00")
        );
        assert_eq!(from_timestamp(&json!(-1)), None);
        assert_eq!(from_timestamp(&json!(1.5)), None);
        assert_eq!(from_timestamp(&json!(MAX_SECONDS + 1)), None);
    }

    #[test]
    fn iso_times_convert_to_utc() {
        assert_eq!(
            from_iso(&json!("2026-06-15T20:00:00+02:00")).as_deref(),
            Some("2026-06-15T18:00:00+00:00")
        );
        assert_eq!(
            from_iso(&json!("2026-01-01T00:30:00.25-01:00")).as_deref(),
            Some("2026-01-01T01:30:00.250000+00:00")
        );
        assert_eq!(
            from_iso(&json!("2026-03-01T00:00:00Z")).as_deref(),
            Some("2026-03-01T00:00:00+00:00")
        );
        assert_eq!(from_iso(&json!("2026-06-15T20:00:00")), None);
        assert_eq!(from_iso(&json!("2026-02-30T20:00:00Z")), None);
        assert_eq!(from_iso(&json!("not a time")), None);
    }

    /// Expected values come from Python 3.11's `datetime.fromisoformat`.
    #[test]
    fn iso_week_dates_and_fractional_offsets_match_python() {
        let utc = |text: &str| from_iso(&json!(text));
        for (text, expected) in [
            ("2026-W24-1T20:00:00+02:00", "2026-06-08T18:00:00+00:00"),
            ("2026W241T20:00:00Z", "2026-06-08T20:00:00+00:00"),
            ("2026-W24T20:00:00Z", "2026-06-08T20:00:00+00:00"),
            ("2026W24T20:00:00Z", "2026-06-08T20:00:00+00:00"),
            ("2026-W53-1T00:00:00Z", "2026-12-28T00:00:00+00:00"),
            ("2020-W53-7T00:00:00Z", "2021-01-03T00:00:00+00:00"),
            ("0001-W01-1T00:00:00Z", "0001-01-01T00:00:00+00:00"),
            (
                "2026-06-15T20:00:00+02:00:30.5",
                "2026-06-15T17:59:29.500000+00:00",
            ),
            (
                "2026-06-15T20:00:00.75-01:00:00.5",
                "2026-06-15T21:00:01.250000+00:00",
            ),
            ("2026-06-15T20:00:00+00:75", "2026-06-15T18:45:00+00:00"),
            ("2026-06-15T20:00:00+00:00:60", "2026-06-15T19:59:00+00:00"),
            (
                "2026-06-15T20:00:00+23:59:59.999999",
                "2026-06-14T20:00:00.000001+00:00",
            ),
            ("9999-W52-5T00:00:00Z", "9999-12-31T00:00:00+00:00"),
        ] {
            assert_eq!(utc(text).as_deref(), Some(expected), "{text}");
        }
        for text in [
            "2025-W53-1T00:00:00Z",
            "2026-W00-1T00:00:00Z",
            "2026-W24-8T00:00:00Z",
            "2026-W241T00:00:00Z",
            "2026-166T20:00:00Z",
            "2026-06-15T20:00:00+24:00",
            "2026-06-15T20:00:00+02:00.5",
            "2026-06-15T24:00:00Z",
            "9999-W52-6T01:00:00+02:00",
        ] {
            assert_eq!(utc(text), None, "{text}");
        }
    }
}
