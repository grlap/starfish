//! Cookie expiry dates use the token-based grammar in RFC 6265 section 5.1.1.

use time::{Date, Month, OffsetDateTime, Time};

fn leading_digits(token: &str) -> &str {
    &token[..token.bytes().take_while(u8::is_ascii_digit).count()]
}

fn clock(token: &str) -> Option<(u8, u8, u8)> {
    let (hour, rest) = token.split_once(':')?;
    let (minute, second) = rest.split_once(':')?;
    let field = |s: &str| {
        if (1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) {
            s.parse().ok()
        } else {
            None
        }
    };
    Some((field(hour)?, field(minute)?, field(leading_digits(second))?))
}

fn month_token(token: &str) -> Option<Month> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let prefix = token.get(..3)?;
    let index = MONTHS
        .iter()
        .position(|month| prefix.eq_ignore_ascii_case(month))?;
    Month::try_from(index as u8 + 1).ok()
}

pub(super) fn parse(value: &str) -> Option<OffsetDateTime> {
    let mut hms = None;
    let mut day = None;
    let mut month = None;
    let mut year = None;

    for token in value.split(|c| matches!(c, '\t' | ' '..='/' | ';'..='@' | '['..='`' | '{'..='~'))
    {
        if hms.is_none() {
            hms = clock(token);
            if hms.is_some() {
                continue;
            }
        }
        let digits = leading_digits(token);
        if day.is_none() && (1..=2).contains(&digits.len()) {
            day = digits.parse::<u8>().ok();
            continue;
        }
        if month.is_none() {
            month = month_token(token);
            if month.is_some() {
                continue;
            }
        }
        if year.is_none() && (2..=4).contains(&digits.len()) {
            year = digits.parse::<i32>().ok();
        }
    }

    let year = match year? {
        n @ 0..=69 => 2000 + n,
        n @ 70..=99 => 1900 + n,
        n @ 1601.. => n,
        _ => return None,
    };
    let date = Date::from_calendar_date(year, month?, day?).ok()?;
    let (hour, minute, second) = hms?;
    Some(
        date.with_time(Time::from_hms(hour, minute, second).ok()?)
            .assume_utc(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_dates_accept_legacy_tokens_and_validate_calendar_bounds() {
        let reference = parse("Wed, 09 Jun 2021 10:18:14 GMT").unwrap();
        assert_eq!(parse("Wednesday, 09-Jun-21 10:18:14 GMT"), Some(reference));
        assert_eq!(parse("Wed Jun  9 10:18:14 2021"), Some(reference));
        assert_eq!(parse("01 Jan 69 0:0:0").unwrap().year(), 2069);
        assert_eq!(parse("01 Jan 70 0:0:0").unwrap().unix_timestamp(), 0);
        assert_eq!(parse("1 Jan2 2030 0:0:0"), parse("1 Jan 2030 0:0:0"));
        for invalid in [
            "31 Feb 2024 0:0:0",
            "1 Jan 1600 0:0:0",
            "1 Jan 2024 24:00:00",
        ] {
            assert!(parse(invalid).is_none(), "{invalid}");
        }
    }
}
