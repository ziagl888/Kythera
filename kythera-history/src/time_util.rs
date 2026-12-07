//! UTC calendar helpers on milliseconds since the Unix epoch.

use anyhow::{Context, Result};
use time::{Date, Month, OffsetDateTime};

/// Midnight UTC of a `YYYY-MM-DD` date.
pub fn date_ms(text: &str) -> Result<i64> {
    let mut parts = text.split('-');
    let mut next = || -> Result<u32> {
        parts
            .next()
            .context("date needs YYYY-MM-DD")?
            .parse()
            .context("date needs digits")
    };
    let (y, m, d) = (next()?, next()?, next()?);
    let month = Month::try_from(u8::try_from(m)?)?;
    let date = Date::from_calendar_date(i32::try_from(y)?, month, u8::try_from(d)?)?;
    Ok(date.midnight().assume_utc().unix_timestamp() * 1_000)
}

/// `YYYY-MM-DD` of a time.
pub fn format_date(ms: i64) -> String {
    match OffsetDateTime::from_unix_timestamp(ms.div_euclid(1_000)) {
        Ok(t) => format!("{:04}-{:02}-{:02}", t.year(), u8::from(t.month()), t.day()),
        Err(_) => ms.to_string(),
    }
}

/// Calendar year of a time.
pub fn year(ms: i64) -> i32 {
    OffsetDateTime::from_unix_timestamp(ms.div_euclid(1_000)).map_or(0, OffsetDateTime::year)
}

/// Every Monday 00:00 UTC in `[from, to)`.
pub fn mondays(from: i64, to: i64) -> Vec<i64> {
    const DAY: i64 = 86_400_000;
    const WEEK: i64 = 7 * DAY;
    // 1970-01-05 was a Monday.
    const FIRST: i64 = 4 * DAY;
    let mut t = FIRST + (from - FIRST + WEEK - 1).div_euclid(WEEK) * WEEK;
    let mut out = Vec::new();
    while t < to {
        out.push(t);
        t += WEEK;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip_and_mondays_are_mondays() -> Result<()> {
        let from = date_ms("2025-07-01")?;
        let m = mondays(from, date_ms("2025-07-21")?);
        let text: Vec<String> = m.iter().map(|&t| format_date(t)).collect();
        assert_eq!(text, ["2025-07-07", "2025-07-14"]);
        assert_eq!(mondays(m[0], m[0] + 1), [m[0]]);
        assert_eq!(year(from), 2025);
        Ok(())
    }
}
