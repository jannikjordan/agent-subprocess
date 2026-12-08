//! UTC timestamps for rate limit resets, formatted like Python's
//! `datetime.isoformat()` for an aware UTC value.

use serde_json::Value;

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

/// Parse `HH[:MM[:SS[.f]]]` or the compact form into seconds and microseconds.
fn parse_clock(text: &str) -> Option<(i64, u32)> {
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
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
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
    Some((hour * 3600 + minute * 60 + second, micros))
}

/// Parse a UTC offset: `Z`, `±HH`, `±HHMM`, `±HH:MM` or `±HH:MM:SS`.
fn parse_offset(text: &str) -> Option<i64> {
    if text == "Z" || text == "z" {
        return Some(0);
    }
    let sign = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (seconds, micros) = parse_clock(&text[1..])?;
    (micros == 0 && seconds < 86_400).then_some(sign * seconds)
}

/// An ISO 8601 date and time with an offset, converted to UTC.
/// A value without an offset is rejected, as the reference package does.
pub fn from_iso(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if !text.is_ascii() || text.len() < 11 {
        return None;
    }
    let (date, rest) = if text.as_bytes().get(4) == Some(&b'-') {
        (&text[..10], &text[10..])
    } else {
        (&text[..8], &text[8..])
    };
    let compact = date.replace('-', "");
    if compact.len() != 8 || (date.len() == 10 && (&date[4..5], &date[7..8]) != ("-", "-")) {
        return None;
    }
    let year = digits(&compact[..4])?;
    let month = digits(&compact[4..6])?;
    let day = digits(&compact[6..8])?;
    if year < 1 || !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let separator = rest.as_bytes().first()?;
    if !matches!(separator, b'T' | b't' | b' ') {
        return None;
    }
    let time = &rest[1..];
    let split = time.find(['Z', 'z', '+', '-'])?;
    let (clock, offset) = time.split_at(split);
    let (seconds, micros) = parse_clock(clock)?;
    let offset = parse_offset(offset)?;
    let local = days_from_civil(year, month, day) * 86_400 + seconds;
    format(local - offset, micros)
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
}
