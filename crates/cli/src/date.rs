//! `YYYY-MM-DD` (UTC midnight) to `Timestamp`, without a date crate.

use anyhow::{Context, bail};
use bot_core::Timestamp;

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(y) => 29,
        _ => 28,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`]: (year, month, day) of a day number
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `YYYY-MM-DD HH:MM UTC`, for messages.
pub fn format(t: Timestamp) -> String {
    let ms = t.as_millis();
    let (days, rest) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (y, m, d) = civil_from_days(days);
    let (h, min) = (rest / 3_600_000, rest % 3_600_000 / 60_000);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02} UTC")
}

/// `YYYY-MM-DD HH:MM:SS.mmm UTC`: an event time to the millisecond (a
/// candle closes at `…:59:59.999`), for `replay`.
pub fn format_ms(t: Timestamp) -> String {
    let ms = t.as_millis();
    let (days, rest) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (y, m, d) = civil_from_days(days);
    let (h, min, sec, milli) = (
        rest / 3_600_000,
        rest % 3_600_000 / 60_000,
        rest % 60_000 / 1000,
        rest % 1000,
    );
    format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{sec:02}.{milli:03} UTC")
}

/// Parses a UTC time: `YYYY-MM-DD` (midnight), or with `THH:MM` or
/// `THH:MM:SS` (a space works for the `T`; a trailing `Z` is allowed).
pub fn parse_time(s: &str) -> anyhow::Result<Timestamp> {
    let t = s.trim().trim_end_matches('Z');
    let (day, clock) = match t.split_once(['T', ' ']) {
        Some((d, c)) => (d, Some(c)),
        None => (t, None),
    };
    let midnight = parse(day)?;
    let Some(clock) = clock else {
        return Ok(midnight);
    };
    let want = || format!("time {s:?}: want YYYY-MM-DD[THH:MM[:SS]] (UTC)");
    let parts: Vec<i64> = clock
        .split(':')
        .map(|p| p.parse::<i64>().with_context(want))
        .collect::<anyhow::Result<_>>()?;
    let (h, m, sec) = match parts.as_slice() {
        [h, m] => (*h, *m, 0),
        [h, m, sec] => (*h, *m, *sec),
        _ => bail!(want()),
    };
    if !(0..24).contains(&h) || !(0..60).contains(&m) || !(0..60).contains(&sec) {
        bail!("time {s:?}: no such time of day");
    }
    Ok(Timestamp::from_millis(
        midnight.as_millis() + h * 3_600_000 + m * 60_000 + sec * 1000,
    ))
}

/// Parses `YYYY-MM-DD` as UTC midnight.
pub fn parse(s: &str) -> anyhow::Result<Timestamp> {
    let parts: Vec<&str> = s.split('-').collect();
    let [y, m, d] = parts.as_slice() else {
        bail!("date {s:?}: want YYYY-MM-DD");
    };
    let num = |p: &str| {
        p.parse::<i64>()
            .with_context(|| format!("date {s:?}: want YYYY-MM-DD"))
    };
    let (y, m, d) = (num(y)?, num(m)?, num(d)?);
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        bail!("date {s:?}: no such day");
    }
    Ok(Timestamp::from_millis(
        days_from_civil(y, m, d) * 86_400_000,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_of_day() {
        // 2024-01-01 00:00 UTC = 1704067200000; 03:00 is 3 hours on.
        let three = 1_704_067_200_000 + 3 * 3_600_000;
        assert_eq!(parse_time("2024-01-01T03:00").unwrap().as_millis(), three);
        assert_eq!(
            parse_time("2024-01-01 03:00:00Z").unwrap().as_millis(),
            three
        );
        assert_eq!(
            parse_time("2024-01-01").unwrap().as_millis(),
            1_704_067_200_000
        );
        assert!(parse_time("2024-01-01T24:00").is_err());
        assert!(parse_time("2024-01-01T03").is_err());
        assert_eq!(
            format_ms(Timestamp::from_millis(three - 1)),
            "2024-01-01 02:59:59.999 UTC"
        );
    }

    #[test]
    fn known_dates() {
        assert_eq!(parse("1970-01-01").unwrap().as_millis(), 0);
        // Binance's first 2024 hourly kline opens at 1704067200000.
        assert_eq!(parse("2024-01-01").unwrap().as_millis(), 1_704_067_200_000);
        assert_eq!(parse("2024-03-01").unwrap().as_millis(), 1_709_251_200_000);
    }

    #[test]
    fn formats_what_it_parses() {
        assert_eq!(format(Timestamp::from_millis(0)), "1970-01-01 00:00 UTC");
        // 2024-02-20T03:00:00Z, checked with Python's datetime.
        assert_eq!(
            format(Timestamp::from_millis(1_708_398_000_000)),
            "2024-02-20 03:00 UTC"
        );
        for day in ["2000-02-29", "2024-12-31", "1999-03-01"] {
            assert_eq!(format(parse(day).unwrap()), format!("{day} 00:00 UTC"));
        }
    }

    #[test]
    fn rejects_bad_dates() {
        assert!(parse("2024-02-29").is_ok());
        for bad in [
            "2023-02-29",
            "2024-13-01",
            "2024-1",
            "2024-01-00",
            "x-01-01",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
