//! Bars from a data source other than the venue.
//!
//! A backtest has a venue (filters, fees, fill model, asset class) and a
//! source for its bars, by default the venue's own. A [`BarSourcing`]
//! names, per venue instrument, the source series standing in for its bars
//! (`etoro:SPY.RTH` ← `tiingo:SPY`). The source's cache stays its own
//! (`klines/<source>/<TICKER>-<iv>.jsonl`, ids `<source>:<TICKER>`): it is
//! never written into the venue's, so dropping the source gives back the
//! venue's bars untouched. [`crate::DataDir::with_sourcing`] reads the
//! source series in place of the venue's and [`recut`]s each bar to the
//! venue's instrument and bar cut, so everything downstream (warm-up, gap
//! cuts, splits, the fill model) sees one series of the venue's instrument.
//!
//! Bar cut: a strategy decides at a bar's close and fills at the next
//! bar's open, so a source's day must close when the venue's does, or the
//! backtest decides at another hour than a run would. Day bars are
//! re-stamped to the venue's day ([`DayCut`]); the trading date of a
//! source's day bar is the UTC date 12 hours after its open (Tiingo opens
//! at the date's 00:00 UTC, Alpaca at New York midnight: both land on it).
//! Intraday bars keep their times (hours are hours everywhere).
//!
//! Live and paper runs never use a source: fills happen at the venue's
//! prices, so a run reads the venue's own feed (invariant 3 holds for the
//! strategy's code path; the bars differ, which the caller says aloud).

use bot_core::{Candle, CandleSpec, InstrumentId, Interval, Timestamp, VenueId};
use exchange::paper::{UsSession, new_york_behind_utc_hours};
use std::collections::HashMap;

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;

/// How a venue cuts its day bars: a source's days are re-stamped to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DayCut {
    /// eToro's history bars: trading day D runs 17:00 New York of the
    /// calendar day before D to 17:00 New York of D (Monday's from Sunday
    /// 17:00; checked on every cached eToro daily file 2026-12-28).
    NewYork17,
    /// Alpaca's: New York midnight of D, 24 hours (its `t` stamp).
    NewYorkMidnight,
}

/// Where one venue instrument's bars come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourcedSeries {
    /// The source's series (`tiingo:SPY`).
    pub from: InstrumentId,
    /// Drop intraday bars wholly outside US regular hours (9:30–16:00 New
    /// York): the venue symbol trades only then (eToro `.RTH`), while the
    /// source's intraday bars include pre- and after-market trades.
    pub regular_hours: bool,
}

/// A backtest's bar source: every mapped venue instrument's bars come from
/// it; unmapped ones from the venue's own cache.
#[derive(Clone, Debug)]
pub struct BarSourcing {
    /// The source's id (its cache directory).
    pub source: VenueId,
    /// The venue's day cut.
    pub day_cut: DayCut,
    /// Venue instrument → source series.
    pub series: HashMap<InstrumentId, SourcedSeries>,
}

/// The New York-local `hour`:00 of UTC day number `day`, in UTC ms.
fn new_york_at(day: i64, hour: i64) -> i64 {
    // The offset is read at 5:00 UTC past local midnight-ish (before any
    // 2:00-local switch that day: 5:00 UTC is midnight EST / 1:00 EDT) for
    // midnight, and late in the day for 17:00 (the switch is long past).
    let probe = if hour < 2 { 5 } else { 22 };
    let behind = new_york_behind_utc_hours(Timestamp::from_millis(day * DAY_MS + probe * HOUR_MS));
    day * DAY_MS + (hour + behind) * HOUR_MS
}

/// `bars` of a source as bars of venue instrument `to`, oldest first:
/// day bars re-stamped to `cut` (trading date = UTC date of open + 12 h),
/// intraday bars as they are, outside regular hours dropped when
/// `regular_hours`. Prices and volumes unchanged.
pub fn recut(
    bars: Vec<Candle>,
    to: &InstrumentId,
    cut: DayCut,
    regular_hours: bool,
) -> Result<Vec<Candle>, bot_core::Error> {
    let mut out = Vec::with_capacity(bars.len());
    for c in bars {
        let mut spec = CandleSpec::from(c);
        spec.instrument = to.clone();
        if spec.interval == Interval::D1 {
            let date = (spec.open_time.as_millis() + 12 * HOUR_MS).div_euclid(DAY_MS);
            let (open, close) = match cut {
                DayCut::NewYork17 => (new_york_at(date - 1, 17), new_york_at(date, 17) - 1),
                DayCut::NewYorkMidnight => {
                    let open = new_york_at(date, 0);
                    (open, open + DAY_MS - 1)
                }
            };
            spec.open_time = Timestamp::from_millis(open);
            spec.close_time = Timestamp::from_millis(close);
        } else if regular_hours {
            let regular = |t| UsSession::at(t) == UsSession::Regular;
            if !regular(spec.open_time) && !regular(spec.close_time) {
                continue;
            }
        }
        out.push(Candle::new(spec)?);
    }
    out.sort_by_key(|c| c.open_time);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{Notional, Price, Qty};
    use rust_decimal_macros::dec;

    fn bar(id: &str, iv: Interval, open: i64) -> Candle {
        Candle::new(CandleSpec {
            instrument: id.parse().unwrap(),
            interval: iv,
            open_time: Timestamp::from_millis(open),
            close_time: Timestamp::from_millis(open + iv.as_millis() - 1),
            open: Price::new(dec!(100)),
            high: Price::new(dec!(102)),
            low: Price::new(dec!(99)),
            close: Price::new(dec!(101)),
            volume: Qty::new(dec!(10)),
            quote_volume: Notional::new(dec!(1000)),
        })
        .unwrap()
    }

    fn spy() -> InstrumentId {
        "etoro:SPY.RTH".parse().unwrap()
    }

    /// Days by hand: 2024-03-08 (Fri, EST) = day 19,790; 2024-03-11 (Mon,
    /// first EDT weekday) = 19,793; 2024-11-04 (Mon, back on EST) = 20,031.
    /// The expected stamps are eToro's own cached SPY.RTH bars of those
    /// days (open 2024-03-07 22:00, 2024-03-10 21:00, 2024-11-03 22:00 UTC).
    #[test]
    fn days_land_on_etoros_17_00_new_york_cut_across_daylight_saving() {
        let tiingo = |day: i64| bar("tiingo:SPY", Interval::D1, day * DAY_MS);
        let out = recut(
            vec![tiingo(19_790), tiingo(19_793), tiingo(20_031)],
            &spy(),
            DayCut::NewYork17,
            true,
        )
        .unwrap();
        let stamps: Vec<(i64, i64)> = out
            .iter()
            .map(|c| (c.open_time.as_millis(), c.close_time.as_millis()))
            .collect();
        let h = HOUR_MS;
        assert_eq!(
            stamps,
            vec![
                (19_789 * DAY_MS + 22 * h, 19_790 * DAY_MS + 22 * h - 1),
                (19_792 * DAY_MS + 21 * h, 19_793 * DAY_MS + 21 * h - 1),
                (20_030 * DAY_MS + 22 * h, 20_031 * DAY_MS + 22 * h - 1),
            ]
        );
        assert!(out.iter().all(|c| c.instrument == spy()));
        assert_eq!(out[0].close, Price::new(dec!(101)));
        assert_eq!(out[0].volume, Qty::new(dec!(10)));
    }

    /// An Alpaca day (New York midnight) and a Tiingo day (UTC midnight)
    /// of the same date are the same venue day; Alpaca's cut keeps
    /// Alpaca's stamp (2023-09-29 = day 19,629, 04:00 UTC: its docs' bar).
    #[test]
    fn both_day_stamps_name_one_trading_date() {
        let alpaca = bar("alpaca:AAPL", Interval::D1, 19_629 * DAY_MS + 4 * HOUR_MS);
        let tiingo = bar("tiingo:AAPL", Interval::D1, 19_629 * DAY_MS);
        let to: InstrumentId = "alpaca:AAPL".parse().unwrap();
        for b in [alpaca.clone(), tiingo] {
            let c = &recut(vec![b], &to, DayCut::NewYorkMidnight, false).unwrap()[0];
            assert_eq!(
                (c.open_time, c.close_time),
                (alpaca.open_time, alpaca.close_time)
            );
        }
        // 2024-01-02 (EST): midnight New York = 05:00 UTC.
        let winter = bar("tiingo:AAPL", Interval::D1, 19_724 * DAY_MS);
        let c = &recut(vec![winter], &to, DayCut::NewYorkMidnight, false).unwrap()[0];
        assert_eq!(c.open_time.as_millis(), 19_724 * DAY_MS + 5 * HOUR_MS);
    }

    /// 2024-07-01 (EDT): 9:30–16:00 New York = 13:30–20:00 UTC. Hourly
    /// bars opening 12:00 (8:00 local) and 20:00 (16:00) are outside; 13:00
    /// (ends in the session) and 19:00 are in. Without the filter all stay.
    #[test]
    fn intraday_bars_keep_their_hours_and_regular_hours_filter() {
        let day = 19_905 * DAY_MS;
        let bars: Vec<Candle> = [12, 13, 19, 20]
            .iter()
            .map(|h| bar("alpaca:SPY", Interval::H1, day + h * HOUR_MS))
            .collect();
        let kept = recut(bars.clone(), &spy(), DayCut::NewYork17, true).unwrap();
        let hours: Vec<i64> = kept
            .iter()
            .map(|c| (c.open_time.as_millis() - day) / HOUR_MS)
            .collect();
        assert_eq!(hours, vec![13, 19]);
        let all = recut(bars, &spy(), DayCut::NewYork17, false).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].open_time.as_millis(), day + 12 * HOUR_MS);
    }
}
