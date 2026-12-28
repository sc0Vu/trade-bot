//! `--source`: where a backtest's bars come from, apart from the venue.
//!
//! The venue (`--venue`) still decides filters, fees, the fill model and
//! the asset class; the source only replaces the bars, cached under its
//! own directory (`data/klines/<source>/<TICKER>-<iv>.jsonl`) and re-cut
//! to the venue's day ([`backtest::source`]). Sources serve US stocks and
//! ETFs, so only stock venues take one: eToro (history bars cut at 17:00
//! New York) and Alpaca (New York midnight).
//!
//! Runs (`run`) have no `--source`: a run fills at the venue's prices, so
//! it reads the venue's own feed; a backtest on a source's bars says so in
//! a note.

use crate::config::Venue;
use anyhow::Context;
use backtest::{
    BarSource, BarSourcing, DataDir, DayCut, FetchSummary, HistorySource, SourcedSeries,
};
use bot_core::{InstrumentId, Interval, Symbol, Timestamp, VenueId};
use std::collections::HashMap;

/// A data source for bars (not a venue: nothing trades there).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Tiingo end-of-day US stocks and ETFs, from 1990s (`TIINGO_API_KEY`,
    /// free account; personal use). Day bars only, raw (unadjusted) prices.
    Tiingo,
    /// Alpaca's free IEX bars (`ALPACA_API_KEY_ID` / `ALPACA_API_SECRET_KEY`),
    /// from 2016, minute to day, raw. IEX trades only.
    Alpaca,
}

impl Source {
    /// The source's id: its cache directory and the venue part of its
    /// series' ids (`tiingo:SPY`).
    pub fn id(self) -> VenueId {
        let name = match self {
            Self::Tiingo => exchange::tiingo::SOURCE,
            Self::Alpaca => exchange::alpaca::VENUE,
        };
        VenueId::new(name).unwrap_or_else(|_| unreachable!("valid source id"))
    }

    /// The source's ticker for a venue symbol without an explicit mapping:
    /// eToro's `.RTH` twin is the same stock (`SPY.RTH` → `SPY`); Tiingo
    /// writes share classes with a dash (`BRK.B` → `BRK-B`), Alpaca with a
    /// dot.
    fn default_ticker(self, venue_symbol: &Symbol) -> anyhow::Result<Symbol> {
        let s = venue_symbol.as_str();
        let base = s.strip_suffix(".RTH").unwrap_or(s);
        let t = match self {
            Self::Tiingo => base.replace('.', "-"),
            Self::Alpaca => base.to_owned(),
        };
        Symbol::new(&t).with_context(|| format!("{venue_symbol}: source ticker {t:?}"))
    }

    /// `venue`'s day cut, refused where this source can't stand in for
    /// the venue's bars or doesn't serve `interval`.
    pub fn day_cut(self, venue: Venue, interval: Interval) -> anyhow::Result<DayCut> {
        let cut = match venue {
            Venue::Etoro => DayCut::NewYork17,
            Venue::Alpaca if self == Self::Alpaca => anyhow::bail!(
                "--source alpaca on --venue alpaca is the venue's own bars: drop --source"
            ),
            Venue::Alpaca => DayCut::NewYorkMidnight,
            other => anyhow::bail!(
                "--source serves US stocks and ETFs: venues etoro and alpaca, not {}",
                other.id()
            ),
        };
        match (self, interval) {
            (Self::Tiingo, Interval::D1) => {}
            (Self::Tiingo, iv) => anyhow::bail!(
                "--source tiingo serves day bars only (--interval 1d), not {}",
                iv.code()
            ),
            // Alpaca's 4-hour alignment is unverified; 1s isn't served.
            (Self::Alpaca, Interval::S1 | Interval::H4) => anyhow::bail!(
                "--source alpaca: interval {} not served here (1m, 5m, 15m, 1h, 1d)",
                interval.code()
            ),
            (Self::Alpaca, _) => {}
        }
        Ok(cut)
    }
}

/// One `--source-symbol` pair, `VENUE_SYMBOL=SOURCE_TICKER`.
pub fn parse_pair(s: &str) -> anyhow::Result<(Symbol, Symbol)> {
    let (v, t) = s
        .split_once('=')
        .with_context(|| format!("{s:?}: want VENUE_SYMBOL=SOURCE_TICKER (SPY.RTH=SPY)"))?;
    Ok((Symbol::new(v.trim())?, Symbol::new(t.trim())?))
}

/// The bar source flags of `fetch-data`, `backtest` and `sweep`.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct SourceArgs {
    /// Where the bars come from, when not the venue (default: the venue's
    /// own bars). `tiingo` (day bars, key `TIINGO_API_KEY`) or `alpaca`
    /// (IEX bars, Alpaca keys), for eToro and Alpaca stocks and ETFs.
    /// Cached apart (`data/klines/<source>/`); filters and fees stay the
    /// venue's. Live runs always trade on the venue's own prices.
    #[arg(long, value_enum)]
    pub source: Option<Source>,
    /// Venue symbol → source ticker, comma-separated (`SPY.RTH=SPY`).
    /// Unmapped symbols: `.RTH` dropped, Tiingo share classes with a dash.
    #[arg(long, value_delimiter = ',', value_parser = parse_pair, requires = "source")]
    pub source_symbol: Vec<(Symbol, Symbol)>,
}

impl SourceArgs {
    /// The source series standing in for venue symbol `s`.
    fn series(&self, source: Source, s: &Symbol) -> anyhow::Result<InstrumentId> {
        let ticker = match self.source_symbol.iter().find(|(v, _)| v == s) {
            Some((_, t)) => t.clone(),
            None => source.default_ticker(s)?,
        };
        Ok(InstrumentId::new(source.id(), ticker))
    }

    /// Every `--source-symbol` must name one of `symbols`: a typo would
    /// otherwise fall back to the default ticker unnoticed.
    fn check_mapped(&self, symbols: &[&Symbol]) -> anyhow::Result<()> {
        for (v, _) in &self.source_symbol {
            anyhow::ensure!(
                symbols.contains(&v),
                "--source-symbol {v}: not one of the symbols"
            );
        }
        Ok(())
    }

    /// The backtest's bar sourcing for `ids` (none without `--source`),
    /// with the notes a reader of its results must see.
    pub fn sourcing(
        &self,
        venue: Venue,
        ids: &[InstrumentId],
        interval: Interval,
        notes: &mut Vec<String>,
    ) -> anyhow::Result<Option<BarSourcing>> {
        let Some(source) = self.source else {
            return Ok(None);
        };
        let day_cut = source.day_cut(venue, interval)?;
        self.check_mapped(&ids.iter().map(InstrumentId::symbol).collect::<Vec<_>>())?;
        let mut series = HashMap::new();
        let mut pairs = Vec::new();
        for id in ids {
            let from = self.series(source, id.symbol())?;
            pairs.push(format!("{id} ← {from}"));
            let regular_hours = venue == Venue::Etoro && id.symbol().as_str().ends_with(".RTH");
            series.insert(
                id.clone(),
                SourcedSeries {
                    from,
                    regular_hours,
                },
            );
        }
        let v = venue.id();
        notes.push(format!(
            "warning: bars from {} ({}), not {v}: live and paper runs trade {v}'s own prices, \
             so expect differences (opens, gaps, holidays, bad prints); the venue's filters and \
             fees still apply",
            source.id(),
            pairs.join(", ")
        ));
        if interval == Interval::D1 {
            notes.push(match venue {
                Venue::Etoro => format!(
                    "note: {}'s regular-session days are stamped as eToro's history days (17:00 \
                     to 17:00 New York): open = the 9:30 open, where eToro's .RTH day opens at \
                     the previous close and a plain (24/5) symbol at the evening's price",
                    source.id()
                ),
                _ => format!(
                    "note: {}'s days are stamped as Alpaca's (New York midnight)",
                    source.id()
                ),
            });
        } else if venue == Venue::Etoro {
            notes.push(
                "note: Alpaca's IEX bars cover 4:00 to 20:00 New York (a .RTH symbol keeps only \
                 bars touching 9:30 to 16:00); a plain eToro symbol's overnight session has no \
                 bars"
                    .to_owned(),
            );
        }
        if source == Source::Alpaca {
            notes.push(
                "note: alpaca bars are IEX trades only, a small share of US volume: highs, lows \
                 and volume can differ from the consolidated tape"
                    .to_owned(),
            );
        }
        Ok(Some(BarSourcing {
            source: source.id(),
            day_cut,
            series,
        }))
    }

    /// `dir` reading `ids`' bars from the source when one is set.
    pub fn data_dir(
        &self,
        dir: DataDir,
        venue: Venue,
        ids: &[InstrumentId],
        interval: Interval,
        notes: &mut Vec<String>,
    ) -> anyhow::Result<DataDir> {
        Ok(match self.sourcing(venue, ids, interval, notes)? {
            Some(s) => dir.with_sourcing(s),
            None => dir,
        })
    }
}

/// What `fetch-data --source` reads bars with: the source's client, its
/// key from the environment only (invariant 6).
pub fn client(
    source: Source,
    alpaca: exchange::alpaca::Account,
) -> anyhow::Result<Box<dyn BarSource>> {
    Ok(match source {
        Source::Tiingo => Box::new(exchange::tiingo::TiingoClient::new(
            exchange::tiingo::REST_URL,
            exchange::tiingo::TiingoKey::from_env()?,
        )),
        Source::Alpaca => Box::new(exchange::alpaca::AlpacaClient::new(
            exchange::alpaca::DATA_URL,
            alpaca,
            exchange::alpaca::AlpacaKeys::from_env()?,
        )),
    })
}

/// `fetch-data` of venue instrument `id` with a source: the venue's
/// filters and fee from `venue`, the bars from `bars` into the source's
/// own cache. Returns the source series and what was fetched.
#[allow(clippy::too_many_arguments)]
pub async fn fetch(
    args: &SourceArgs,
    source: Source,
    venue: &dyn HistorySource,
    bars: &dyn BarSource,
    dir: &DataDir,
    id: &InstrumentId,
    interval: Interval,
    from: Timestamp,
    to: Timestamp,
) -> anyhow::Result<(InstrumentId, FetchSummary)> {
    let series = args.series(source, id.symbol())?;
    backtest::fetch_reference(venue, dir, id)
        .await
        .with_context(|| format!("fetching {id}'s filters"))?;
    let s = backtest::fetch_bars(bars, dir, &series, interval, from, to)
        .await
        .with_context(|| format!("fetching {series} for {id}"))?;
    Ok((series, s))
}

/// Checks `fetch-data`'s flags before anything is downloaded.
pub fn check_fetch(
    args: &SourceArgs,
    venue: Venue,
    symbols: &[Symbol],
    interval: Interval,
) -> anyhow::Result<()> {
    if let Some(s) = args.source {
        s.day_cut(venue, interval)?;
        args.check_mapped(&symbols.iter().collect::<Vec<_>>())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sym(s: &str) -> Symbol {
        Symbol::new(s).unwrap()
    }

    fn args(source: Source, map: &[(&str, &str)]) -> SourceArgs {
        SourceArgs {
            source: Some(source),
            source_symbol: map.iter().map(|(v, t)| (sym(v), sym(t))).collect(),
        }
    }

    #[test]
    fn tickers_drop_rth_and_follow_each_sources_share_class_spelling() {
        let a = args(Source::Tiingo, &[("AAPL", "AAPL-X")]);
        let s = |v| a.series(Source::Tiingo, &sym(v)).unwrap().to_string();
        assert_eq!(s("SPY.RTH"), "tiingo:SPY");
        assert_eq!(s("SPY"), "tiingo:SPY");
        assert_eq!(s("BRK.B"), "tiingo:BRK-B");
        assert_eq!(s("AAPL"), "tiingo:AAPL-X");
        let b = args(Source::Alpaca, &[]);
        assert_eq!(
            b.series(Source::Alpaca, &sym("BRK.B.RTH"))
                .unwrap()
                .to_string(),
            "alpaca:BRK.B"
        );
        assert_eq!(
            parse_pair("spy.rth=spy").unwrap(),
            (sym("SPY.RTH"), sym("SPY"))
        );
        assert!(parse_pair("SPY").is_err());
    }

    #[test]
    fn only_stock_venues_and_served_intervals_take_a_source() {
        use Interval::*;
        assert_eq!(
            Source::Tiingo.day_cut(Venue::Etoro, D1).unwrap(),
            DayCut::NewYork17
        );
        assert_eq!(
            Source::Tiingo.day_cut(Venue::Alpaca, D1).unwrap(),
            DayCut::NewYorkMidnight
        );
        assert_eq!(
            Source::Alpaca.day_cut(Venue::Etoro, H1).unwrap(),
            DayCut::NewYork17
        );
        for (s, v, iv) in [
            (Source::Tiingo, Venue::Etoro, H1),
            (Source::Tiingo, Venue::Binance, D1),
            (Source::Alpaca, Venue::Alpaca, D1),
            (Source::Alpaca, Venue::Etoro, H4),
            (Source::Alpaca, Venue::Max, D1),
        ] {
            assert!(s.day_cut(v, iv).is_err(), "{s:?} {v:?} {iv:?}");
        }
    }

    #[test]
    fn sourcing_maps_each_symbol_notes_parity_and_refuses_stray_mappings() {
        let ids: Vec<InstrumentId> = ["etoro:SPY.RTH", "etoro:QQQ"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let mut notes = Vec::new();
        let s = args(Source::Tiingo, &[])
            .sourcing(Venue::Etoro, &ids, Interval::D1, &mut notes)
            .unwrap()
            .unwrap();
        assert_eq!(s.day_cut, DayCut::NewYork17);
        assert_eq!(s.series[&ids[0]].from.to_string(), "tiingo:SPY");
        assert!(s.series[&ids[0]].regular_hours);
        assert!(!s.series[&ids[1]].regular_hours);
        assert!(
            notes[0].starts_with("warning: bars from tiingo"),
            "{notes:?}"
        );
        assert!(notes[0].contains("trade etoro's own prices"), "{notes:?}");
        let mut none = Vec::new();
        assert!(
            SourceArgs::default()
                .sourcing(Venue::Etoro, &ids, Interval::D1, &mut none)
                .unwrap()
                .is_none()
        );
        assert!(none.is_empty());
        let stray = args(Source::Tiingo, &[("IWM", "IWM")]);
        assert!(
            stray
                .sourcing(Venue::Etoro, &ids, Interval::D1, &mut Vec::new())
                .is_err()
        );
        assert!(check_fetch(&stray, Venue::Etoro, &[sym("SPY")], Interval::D1).is_err());
    }

    /// `backtest`, `sweep` and `fetch-data` take a source; `run` has no
    /// such flag (a run fills at the venue's prices: its own feed).
    #[test]
    fn runs_refuse_a_source_backtests_parse_one() {
        use clap::Parser;
        let parse = |v: &[&str]| crate::Cli::try_parse_from(v.iter().copied());
        assert!(parse(&["trade-bot", "run", "--source", "tiingo"]).is_err());
        let bt = [
            "trade-bot",
            "backtest",
            "--strategy",
            "buy_and_hold",
            "--venue",
            "etoro",
            "--symbol",
            "SPY.RTH",
            "--interval",
            "1d",
            "--from",
            "2020-01-01",
            "--to",
            "2021-01-01",
            "--slippage-bps",
            "1",
            "--source",
            "tiingo",
            "--source-symbol",
            "SPY.RTH=SPY",
        ];
        let crate::Command::Backtest(a) = parse(&bt).unwrap().command else {
            panic!("not backtest");
        };
        assert_eq!(a.source.source, Some(Source::Tiingo));
        assert_eq!(a.source.source_symbol, vec![(sym("SPY.RTH"), sym("SPY"))]);
        // A mapping without a source is refused.
        assert!(parse(&bt[..bt.len() - 4]).is_ok());
        let mut no_source = bt[..bt.len() - 4].to_vec();
        no_source.extend(["--source-symbol", "SPY.RTH=SPY"]);
        assert!(parse(&no_source).is_err());
        let fetch = [
            "trade-bot",
            "fetch-data",
            "--venue",
            "etoro",
            "--symbol",
            "SPY",
            "--interval",
            "1d",
            "--from",
            "2020-01-01",
            "--source",
            "alpaca",
        ];
        assert!(parse(&fetch).is_ok());
    }
}
