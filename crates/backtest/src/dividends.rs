//! Cash dividends replayed by a backtest.
//!
//! eToro's price history is not dividend-adjusted (checked against
//! Nasdaq's closes on MSFT and AAPL, 2023–2026: the ratio holds steady
//! while 2.7% of dividends were paid, and each ex-date drops in both). A
//! backtest on those bars that books no dividend credits a short the
//! ex-date drop and charges a long it. [`read_dividends`] reads the
//! committed list (`config/dividends/<venue>.toml`) the run replays as
//! `CorpAction::Dividend` events.

use crate::DataError;
use bot_core::{InstrumentId, Symbol, Timestamp, VenueId};
use serde::Deserialize;
use std::path::Path;

/// One stock's list: the dividends and from when the list is complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DividendList {
    /// Every symbol of the venue the list applies to (a stock and its
    /// regular-hours twin).
    pub symbols: Vec<Symbol>,
    /// The list holds every dividend with an ex-date from this day on: a
    /// backtest starting earlier misses the older ones (noted).
    pub from: Timestamp,
    /// One per symbol and ex-date, oldest first.
    pub dividends: Vec<bot_core::Dividend>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    stock: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    symbols: Vec<Symbol>,
    from: toml::value::Datetime,
    source: String,
    /// `[ex-date "YYYY-MM-DD", gross per share as text]`: never floats.
    dividends: Vec<(String, String)>,
}

/// Reads `path`, a TOML list of `[[stock]]` tables (`symbols`; `from`, a
/// date: the list is complete from there; `source`; `dividends` =
/// `[["YYYY-MM-DD" ex-date, "0.485" gross per share as paid then, on the
/// unadjusted scale the venue's bars use]]`), for `venue`. Each dividend's
/// cut is its ex-date 00:00 UTC (19:00 or 20:00 New York the day before:
/// a trade dated the day before the ex-date is entitled, after-hours
/// included; the overnight session's are not). A non-UTC-midnight `from`,
/// an amount not exact positive text, an unreadable or duplicate date, a
/// date before `from`, no symbol or no source is an error: the file is
/// evidence.
pub fn read_dividends(path: &Path, venue: &VenueId) -> Result<Vec<DividendList>, DataError> {
    let text = std::fs::read_to_string(path).map_err(|source| DataError::Io {
        path: path.to_owned(),
        source,
    })?;
    parse_dividends(&text, venue, path)
}

/// [`read_dividends`] on text already read; `origin` names it in errors.
pub fn parse_dividends(
    text: &str,
    venue: &VenueId,
    origin: &Path,
) -> Result<Vec<DividendList>, DataError> {
    let corrupt = |reason: String| DataError::Corrupt {
        path: origin.to_owned(),
        line: 0,
        reason,
    };
    let file: File = toml::from_str(text).map_err(|e| corrupt(e.message().to_owned()))?;
    let mut out = Vec::new();
    for e in file.stock {
        let Some(first) = e.symbols.first() else {
            return Err(corrupt("a stock names no symbol".to_owned()));
        };
        let name = first.to_string();
        if e.source.trim().is_empty() {
            return Err(corrupt(format!("{name}: no source")));
        }
        let from = match (e.from.date, e.from.time, e.from.offset) {
            (Some(d), None, None) => day_start(d.year.into(), d.month.into(), d.day.into()),
            _ => {
                return Err(corrupt(format!(
                    "{name}: from must be a date like 2021-01-04"
                )));
            }
        };
        let mut days: Vec<(Timestamp, bot_core::Decimal)> = Vec::new();
        for (date, amount) in &e.dividends {
            let at = parse_day(date)
                .ok_or_else(|| corrupt(format!("{name}: ex-date {date:?} is not YYYY-MM-DD")))?;
            if at < from {
                return Err(corrupt(format!("{name}: ex-date {date} before from")));
            }
            if days.iter().any(|(d, _)| *d == at) {
                return Err(corrupt(format!("{name}: ex-date {date} listed twice")));
            }
            let per_unit = bot_core::Decimal::from_str_exact(amount)
                .map_err(|_| corrupt(format!("{name} {date}: amount must be exact text")))?;
            days.push((at, per_unit));
        }
        days.sort_by_key(|d| d.0);
        let mut dividends = Vec::new();
        for (at, per_unit) in days {
            for symbol in &e.symbols {
                dividends.push(
                    bot_core::Dividend::new(bot_core::DividendSpec {
                        instrument: InstrumentId::new(venue.clone(), symbol.clone()),
                        per_unit,
                        at,
                    })
                    .map_err(|err| corrupt(format!("{name}: {err}")))?,
                );
            }
        }
        out.push(DividendList {
            symbols: e.symbols,
            from,
            dividends,
        });
    }
    Ok(out)
}

fn day_start(y: i64, m: i64, d: i64) -> Timestamp {
    Timestamp::from_millis(crate::listing::days_from_civil(y, m, d) * 86_400_000)
}

/// `YYYY-MM-DD` → that day 00:00 UTC; `None` unless a real date.
fn parse_day(s: &str) -> Option<Timestamp> {
    let mut parts = s.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let len = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    (1..=len).contains(&d).then(|| day_start(y, m, d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    const KO: &str = r#"
[[stock]]
symbols = ["KO", "KO.RTH"]
from = 2024-01-01
source = "test"
dividends = [["2024-06-14", "0.485"], ["2024-03-14", "0.485"]]
"#;

    fn parse(text: &str) -> Result<Vec<DividendList>, DataError> {
        parse_dividends(text, &"etoro".parse().unwrap(), Path::new("t.toml"))
    }

    /// Two ex-dates × two symbols, oldest first; cut = ex-date 00:00 UTC
    /// (2024-03-14 = 19,796 days = 1,710,374,400,000 ms); from = 2024-01-01
    /// (1,704,067,200,000 ms); amount exact.
    #[test]
    fn a_list_becomes_one_dividend_per_symbol_and_date() {
        let l = parse(KO).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].from, Timestamp::from_millis(1_704_067_200_000));
        let d = &l[0].dividends;
        assert_eq!(d.len(), 4);
        assert_eq!(d[0].at, Timestamp::from_millis(1_710_374_400_000));
        assert_eq!(
            (d[0].instrument.to_string(), d[1].instrument.to_string()),
            ("etoro:KO".to_owned(), "etoro:KO.RTH".to_owned())
        );
        assert_eq!(d[0].per_unit, dec!(0.485));
        assert!(d[2].at > d[0].at);
    }

    #[test]
    fn a_bad_list_is_refused() {
        for (bad, why) in [
            (KO.replace("\"0.485\"]]", "0.485]]"), "float"),
            (KO.replace("\"0.485\"]]", "\"0\"]]"), "zero"),
            (KO.replace("2024-06-14", "2024-02-30"), "no such day"),
            (KO.replace("2024-06-14", "2023-12-29"), "before from"),
            (KO.replace("2024-06-14", "2024-03-14"), "twice"),
            (KO.replace("source = \"test\"", "source = \" \""), "source"),
            (KO.replace("[\"KO\", \"KO.RTH\"]", "[]"), "symbol"),
            (
                KO.replace("from = 2024-01-01", "from = 2024-01-01T00:00:00Z"),
                "from",
            ),
        ] {
            assert!(parse(&bad).is_err(), "{why}");
        }
    }
}
