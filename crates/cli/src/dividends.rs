//! Which cash dividends a backtest replays (see `backtest::read_dividends`).
//!
//! eToro lists each stock's dividends itself (`EtoroClient::dividends`):
//! `fetch-data --venue etoro` caches them, one list file per stock under
//! `<data_dir>/dividends/etoro/`, in the committed list's format. eToro's
//! amounts are split-adjusted to today's scale while its bars are not, so
//! each is scaled back by the splits after it (`config/splits/`); eToro
//! rounds the adjusted amount to 4 places, so an old dividend of a much
//! split stock is approximate (NVDA 2018: 0.152 for 0.15). ETFs come with
//! none: list them in `config/dividends/<venue>.toml`, which a backtest
//! reads beside the cache (`--dividends` replaces both).

use anyhow::Context;
use backtest::DividendList;
use bot_core::{Decimal, InstrumentId, Split, Symbol, Timestamp, VenueId};
use exchange::etoro::market::EtoroDividend;
use std::path::{Path, PathBuf};

/// Where `fetch-data` keeps `venue`'s cached lists.
pub fn cache_dir(data_dir: &Path, venue: &VenueId) -> PathBuf {
    data_dir.join("dividends").join(venue.as_str())
}

/// The stock behind an eToro symbol: `KO.RTH` → `KO` (the regular-hours
/// twin has no list of its own, the same dividends).
pub fn base_symbol(s: &Symbol) -> anyhow::Result<Symbol> {
    let text = s.as_str();
    let base = text.strip_suffix(".RTH").unwrap_or(text);
    base.parse().map_err(|e| anyhow::anyhow!("{text}: {e}"))
}

/// `config/dividends/etoro.toml` as committed when this binary was built
/// (ETFs: eToro lists none of theirs).
const ETORO: &str = include_str!("../../../config/dividends/etoro.toml");
/// `config/dividends/alpaca.toml` as committed when this binary was built.
const ALPACA: &str = include_str!("../../../config/dividends/alpaca.toml");

/// The dividends a live `venue` run knows beforehand: the committed list
/// (the source tree's file when present, else the copy built in: eToro's,
/// Alpaca's). On eToro, stocks' come from eToro during the run
/// (`DividendWatch`); on Alpaca the list is all a run knows.
pub fn for_run(venue: &VenueId) -> anyhow::Result<Vec<bot_core::Dividend>> {
    let tree = PathBuf::from(format!("config/dividends/{}.toml", venue.as_str()));
    let lists = if tree.exists() {
        backtest::read_dividends(&tree, venue)?
    } else if venue.as_str() == exchange::etoro::VENUE {
        backtest::parse_dividends(
            ETORO,
            venue,
            Path::new("built-in config/dividends/etoro.toml"),
        )?
    } else if venue.as_str() == exchange::alpaca::VENUE {
        backtest::parse_dividends(
            ALPACA,
            venue,
            Path::new("built-in config/dividends/alpaca.toml"),
        )?
    } else {
        Vec::new()
    };
    Ok(lists.into_iter().flat_map(|l| l.dividends).collect())
}

/// The lists a backtest replays: `explicit` alone when given, else the
/// committed `config/dividends/<venue>.toml` (if present) and every cached
/// list. A stock listed twice is refused (which list holds?). Also
/// returns where they were read, for notes.
pub fn load(
    data_dir: &Path,
    venue: &VenueId,
    explicit: Option<&Path>,
) -> anyhow::Result<(Vec<DividendList>, Vec<PathBuf>)> {
    let mut files = Vec::new();
    if let Some(path) = explicit {
        anyhow::ensure!(path.exists(), "no dividends file at {}", path.display());
        files.push(path.to_owned());
    } else {
        let tree = PathBuf::from(format!("config/dividends/{}.toml", venue.as_str()));
        if tree.exists() {
            files.push(tree);
        }
        let cache = cache_dir(data_dir, venue);
        if cache.is_dir() {
            let mut cached: Vec<PathBuf> = std::fs::read_dir(&cache)
                .with_context(|| format!("reading {}", cache.display()))?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "toml"))
                .collect();
            cached.sort();
            files.extend(cached);
        }
    }
    let mut lists: Vec<DividendList> = Vec::new();
    for f in &files {
        for l in backtest::read_dividends(f, venue)
            .with_context(|| format!("dividends file {}", f.display()))?
        {
            if let Some(s) = l
                .symbols
                .iter()
                .find(|s| lists.iter().any(|o| o.symbols.contains(s)))
            {
                anyhow::bail!("{s}: dividends listed twice (second in {})", f.display());
            }
            lists.push(l);
        }
    }
    Ok((lists, files))
}

/// `amount`, split-adjusted to today's scale, back on the scale of the
/// bars on its ex-date `cut`: × every split of `stock` that came after it.
pub fn unadjust(
    amount: Decimal,
    cut: Timestamp,
    stock: &InstrumentId,
    splits: &[Split],
) -> Decimal {
    splits
        .iter()
        .filter(|s| s.instrument == *stock && cut < s.at)
        .fold(amount, |a, s| a * s.ratio)
}

/// First day a cached list covers. eToro's go back to 2010 (KO, MSFT, JNJ,
/// PCAR from its first quarter, AAPL and NVDA from their first dividend
/// in 2012; demo 2026-12-17), but `config/splits/etoro.toml` holds only
/// the splits from 2020: an older amount can't be scaled back (AAPL's
/// 2013 0.4356 is 3.05 paid before its 2014 7-for-1). Older rows dropped.
pub const LIST_FROM: &str = "2020-01-01";

/// `base`'s list file (it and its `.RTH` twin) from eToro's rows from
/// [`LIST_FROM`]: amounts scaled back ([`unadjust`]). None = a stock that
/// pays none: an empty list, which says so. Only for stocks: eToro lists
/// nothing for an ETF that does pay.
pub fn render(
    venue: &VenueId,
    base: &Symbol,
    rows: &[EtoroDividend],
    splits: &[Split],
    fetched: &str,
) -> anyhow::Result<String> {
    let stock = InstrumentId::new(venue.clone(), base.clone());
    let mut out: Vec<(String, Decimal)> = Vec::new();
    for r in rows.iter().filter(|r| r.ex_date.as_str() >= LIST_FROM) {
        out.push((r.ex_date.clone(), unadjust(r.amount, r.at, &stock, splits)));
    }
    out.sort();
    // Two rows on one day (ordinary + extra) are paid together: summed.
    out.dedup_by(|a, b| {
        let same = a.0 == b.0;
        if same {
            b.1 += a.1;
        }
        same
    });
    let from = LIST_FROM;
    let mut text = format!(
        "# Fetched from eToro (instrument search, historicDividends) on {fetched}\n\
         # by `trade-bot fetch-data`; amounts scaled back by config/splits.\n\
         [[stock]]\nsymbols = [\"{base}\", \"{base}.RTH\"]\nfrom = {}\n\
         source = \"eToro historicDividends, fetched {fetched}: split-adjusted amounts \
         (4 places) times later splits\"\ndividends = [\n",
        from
    );
    for (day, amount) in &out {
        text.push_str(&format!("  [\"{day}\", \"{}\"],\n", amount.normalize()));
    }
    text.push_str("]\n");
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn day_ms(day: &str) -> anyhow::Result<Timestamp> {
        exchange::etoro::market::ex_date_cut(day).ok_or_else(|| anyhow::anyhow!("bad day"))
    }

    fn split(ratio: Decimal, at_ms: i64) -> Split {
        Split::new(bot_core::SplitSpec {
            instrument: "etoro:NVDA".parse().unwrap(),
            ratio,
            at: Timestamp::from_millis(at_ms),
        })
        .unwrap()
    }

    /// NVDA: 4-for-1 at 2021-07-19 20:00 UTC, 10-for-1 at 2024-06-07
    /// 20:00. eToro's 0.0038 of 2018-08-29 → × 40 = 0.152; 0.004 of
    /// 2024-03-05 → × 10 = 0.04; 0.01 of 2024-09-12 stays (after both).
    /// Another stock's split doesn't count. Rendered list: oldest first,
    /// two rows on one day summed, before 2020 dropped, parses back.
    #[test]
    fn amounts_are_scaled_back_by_later_splits() {
        let splits = [
            split(dec!(4), 1_626_724_800_000),
            split(dec!(10), 1_717_790_400_000),
        ];
        let nvda: InstrumentId = "etoro:NVDA".parse().unwrap();
        let at = |d: &str| day_ms(d).unwrap();
        assert_eq!(
            unadjust(dec!(0.0038), at("2018-08-29"), &nvda, &splits),
            dec!(0.152)
        );
        assert_eq!(
            unadjust(dec!(0.004), at("2024-03-05"), &nvda, &splits),
            dec!(0.04)
        );
        assert_eq!(
            unadjust(dec!(0.01), at("2024-09-12"), &nvda, &splits),
            dec!(0.01)
        );
        let ko: InstrumentId = "etoro:KO".parse().unwrap();
        assert_eq!(
            unadjust(dec!(0.5), at("2018-08-29"), &ko, &splits),
            dec!(0.5)
        );

        let row = |d: &str, a: Decimal| EtoroDividend {
            at: at(d),
            ex_date: d.to_owned(),
            amount: a,
            kind: "OrdinaryDividend".to_owned(),
        };
        let venue: VenueId = "etoro".parse().unwrap();
        let text = render(
            &venue,
            &"NVDA".parse().unwrap(),
            &[
                row("2024-09-12", dec!(0.01)),
                row("2024-03-05", dec!(0.004)),
                row("2024-03-05", dec!(0.001)),
                row("2018-08-29", dec!(0.0038)),
            ],
            &splits,
            "2026-12-17",
        )
        .unwrap();
        let lists = backtest::parse_dividends(&text, &venue, Path::new("t")).unwrap();
        assert_eq!(lists[0].from, at("2020-01-01"));
        let d = &lists[0].dividends;
        assert_eq!(d.len(), 4, "two days × NVDA, NVDA.RTH; 2018 dropped");
        assert_eq!((d[0].at, d[0].per_unit), (at("2024-03-05"), dec!(0.05)));
        assert_eq!(d[1].instrument.to_string(), "etoro:NVDA.RTH");
        assert_eq!(d[2].per_unit, dec!(0.01));
        let none = render(&venue, &"TSLA".parse().unwrap(), &[], &splits, "x").unwrap();
        let none = backtest::parse_dividends(&none, &venue, Path::new("t")).unwrap();
        assert_eq!(
            (none.len(), none[0].dividends.len()),
            (1, 0),
            "a stock that pays none"
        );
        assert_eq!(
            base_symbol(&"KO.RTH".parse().unwrap()).unwrap().as_str(),
            "KO"
        );
    }

    /// The committed ETF list loads: SPY and QQQ, 2019 on, each with its
    /// twin; SPY's 2024-12-20 distribution 1.965548 per State Street.
    #[test]
    fn the_committed_list_loads() {
        let venue: VenueId = "etoro".parse().unwrap();
        let lists = backtest::read_dividends(
            Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../config/dividends/etoro.toml"
            )),
            &venue,
        )
        .unwrap();
        assert_eq!(lists.len(), 6, "SPY, QQQ, TLT, IEF, EFA, GLD");
        let spy = &lists[0];
        assert_eq!(spy.symbols.len(), 2);
        assert_eq!(spy.dividends.len(), 2 * 31, "31 quarters × SPY, SPY.RTH");
        assert!(
            spy.dividends
                .iter()
                .any(|d| d.at == day_ms("2024-12-20").unwrap() && d.per_unit == dec!(1.965548))
        );
        // iShares pays monthly, plus a second December payment: 8 years × 12.
        let tlt = &lists[2];
        assert_eq!(tlt.dividends.len(), 96);
        assert!(
            tlt.dividends
                .iter()
                .any(|d| d.at == day_ms("2024-12-18").unwrap() && d.per_unit == dec!(0.351032))
        );
        // GLD holds bullion: listed, pays nothing.
        assert!(lists[5].dividends.is_empty());
    }
    /// Alpaca's list: the same two ETFs, one symbol each.
    #[test]
    fn alpacas_list_loads() {
        let venue: VenueId = "alpaca".parse().unwrap();
        let lists = backtest::read_dividends(
            Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../config/dividends/alpaca.toml"
            )),
            &venue,
        )
        .unwrap();
        assert_eq!(lists.len(), 2);
        let spy = &lists[0];
        assert_eq!(spy.symbols.len(), 1);
        assert_eq!(spy.dividends.len(), 31, "31 quarters of SPY");
        // A run outside the source tree (tests run in crates/cli) knows
        // the built-in copy: the same dividends.
        let all: usize = lists.iter().map(|l| l.dividends.len()).sum();
        assert_eq!(for_run(&venue).unwrap().len(), all);
        assert!(
            spy.dividends
                .iter()
                .any(|d| d.at == day_ms("2024-12-20").unwrap() && d.per_unit == dec!(1.965548))
        );
    }
}
