//! Market-wide indicators for display: VIX (Cboe), the S&P 500 against
//! its 200-day average (FRED `SP500`) and the US high-yield credit spread
//! (FRED `BAMLH0A0HYM2`, ICE BofA option-adjusted spread). Public and
//! keyless: no venue, account or running bot involved, so a Binance-only
//! user gets them the same way (`trade-bot fetch-macro`, or the console's
//! refresh).
//!
//! The cache stamps each value with the day it describes, not when it was
//! published (FRED posts the next day; neither source records when). A
//! backtest asked for them (`--indicators`, [`events`]) therefore assumes a
//! delay: the value of day D is taken as known at D + [`KNOWN_AFTER_DAYS`]
//! days, 00:00 UTC, and only then reaches the strategy (invariant 2).
//! Two days, not one: Cboe posts the day's VIX that evening and FRED the
//! next morning US time, so "known at D + 1, 00:00 UTC" would hand a
//! strategy values before they were out. Erring late costs a strategy up
//! to a day of timeliness; erring early would make the backtest better
//! than any live run could be. A run receives them by the same rule
//! (`crate::macro_live`), through the same function ([`known_at`]).
//!
//! The weekly stress index is the exception (`Indicator::release`):
//! FRED dates each `STLFSI4` value by the Friday ending its week and posts
//! it the next Wednesday, 9:00 US Central (Thursday in a holiday week;
//! release calendar 2026, read 2026-12-14: the 2026-12-04 value went up
//! 2026-12-09 11:42 CST). So its day D is taken as known at D + 7 days,
//! 00:00 UTC, after the latest posting; two days would have handed a
//! backtest each week's value about four days before it existed.
//!
//! Rates (FRED, from the Fed's H.15 release: `DFF`, `DTB3`, `DGS2`,
//! `DGS10`, `DFII10`, and FRED's spreads of them `T10Y2Y`, `T10Y3M`,
//! `T10YIE`) are posted the business day after the day they describe,
//! mid-afternoon US time, so Friday's value appears on Monday (checked
//! 2026-12-14, a Monday: `DGS10` ended at Thursday). Their day D is taken
//! as known 2 days after the next weekday after D, 00:00 UTC: a day late
//! in an ordinary week, still after the posting when that weekday is a
//! holiday. The broad dollar index (`DTWEXBGS`, H.10) is released weekly
//! on Monday for the week before: D is known 2 days after the Monday
//! following D's week. Full histories, no licence window (checked
//! 2026-12-14: from 1954 for fed funds and the 3-month bill, 1962 10-year,
//! 1976 2-year, 2003 real yield and breakeven, 2006 dollar index).
//!
//! Four more (added 2026-12-15, formats read that day):
//! - `vix3m`: Cboe's 3-month VIX (`VIX3M_History.csv`, from 2009),
//!   cached raw, shown as VIX / VIX3M (above 1 = inverted, near-term
//!   stress); D + 2 like VIX.
//! - `crypto_fng`: alternative.me's Crypto Fear & Greed (`/fng/?limit=0`,
//!   daily from 2018-02, values as text, stamped by Unix day), published
//!   just after 00:00 UTC of its own day (`time_until_update`): D + 1.
//!   Their terms ask for attribution: the console's page names them.
//! - `stablecoins`: DefiLlama's USD-pegged total (`stablecoincharts/all`,
//!   from 2017-11), a JSON number read from its text, never a float, in
//!   $ billions; D + 2. DefiLlama corrects past values now and then, so a
//!   backtest sees today's history, not what was known then (small).
//! - `net_liquidity`: FRED `WALCL` − `WTREGEN` (Wednesday levels, $
//!   millions, H.4.1) − `RRPONTSYD` (newest at or before, $ billions), in $
//!   billions, weekly from 2003. H.4.1 is out Thursday 16:30 ET (Friday in
//!   a holiday week): D + 3, a Saturday.
//!
//! Hindsight and revisions (checked 2026-12-20, ALFRED's archive of past
//! FRED releases): `STLFSI4` was first published on 2022-11-10 and the
//! broad dollar index rebuilt on 2019-02-04; their earlier history was
//! computed afterwards, so a value dated before the launch is known only
//! from the day after it (`Indicator::launched`, in [`known_at`]: backtest
//! and live alike). Sources that revise published values
//! (`Indicator::revised`) get a warning on every replay: the cache holds
//! today's values, not first releases. With a FRED API key in
//! [`FRED_KEY_ENV`] the revised FRED series are also fetched as first
//! published ([`fetch_first`]) and a backtest replays those instead
//! (ALFRED's keyless downloads are a web form, so the key is the way).
//!
//! History (checked 2026-12-06): Cboe serves VIX from 1990-01-02; FRED
//! serves `SP500` for the last 10 years and the ICE spread for the last 3
//! (their licenses). The cache keeps every row it has seen, so it grows
//! past those windows from the first fetch on. CNN's Fear & Greed index is
//! deliberately absent: its endpoint refuses non-browser clients, and
//! getting past that would mean posing as a browser. Stooq's long S&P
//! history is absent for the same reason (a JavaScript browser check).
//!
//! Because those two windows are too short to test a filter across a
//! crisis, three FRED series without the licence limit stand in for
//! backtests: the Nasdaq Composite (`NASDAQCOM`, from 1971; tech-heavier
//! than the S&P 500, but on the same side of its 200-day average most of
//! the time), Moody's Baa yield over the 10-year Treasury (`BAA10Y`, from
//! 1986; an investment-grade credit spread, smaller than high yield but
//! widening in the same stresses: 2008, 2020) and the St. Louis Fed
//! Financial Stress Index (`STLFSI4`, weekly from 1993; 0 = normal, credit
//! spreads among its inputs). Substitutes, not the same series: a result
//! on them is labelled as such.

use anyhow::{Context, bail};
use bot_core::Decimal;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, UNIX_EPOCH};

/// Observations per indicator sent to the page (about a year of trading
/// days; display only).
pub(crate) const HISTORY_POINTS: usize = 260;
/// Trading days in the S&P 500's moving average.
pub(crate) const SMA_DAYS: usize = 200;
/// Days after the day it describes at which a daily value is taken as
/// known (module docs: why 2).
pub(crate) const KNOWN_AFTER_DAYS: i64 = 2;
/// The same for the weekly `STLFSI4` (module docs: why 7).
pub(crate) const STLFSI_KNOWN_AFTER_DAYS: i64 = 7;
const DAY_MS: i64 = 86_400_000;
/// A series whose newest value is older than this at `--to` is noted:
/// late bars decide on a stale reading.
const STALE_AFTER_DAYS: i64 = 10;

/// Bound on one download (the VIX file is ~400 KB).
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// One of the indicators the cache holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Indicator {
    /// CBOE Volatility Index, daily close (index points).
    Vix,
    /// S&P 500 daily close; shown as % above or below its 200-day average.
    Sp500,
    /// ICE BofA US High Yield option-adjusted spread, in percent.
    HyOas,
    /// Nasdaq Composite daily close; shown like the S&P 500 (long-history
    /// stand-in for it).
    Nasdaq,
    /// Moody's Baa corporate yield minus the 10-year Treasury, in percent
    /// (long-history stand-in for the high-yield spread).
    Baa10y,
    /// St. Louis Fed Financial Stress Index, weekly (0 = normal).
    Stlfsi,
    /// Effective federal funds rate, % (H.15, daily incl. weekends).
    FedFunds,
    /// 3-month Treasury bill, secondary market, % (H.15).
    Tbill3m,
    /// 2-year Treasury constant maturity, % (H.15).
    Ust2y,
    /// 10-year Treasury constant maturity, % (H.15).
    Ust10y,
    /// 10-year minus 2-year Treasury, percentage points.
    Curve10y2y,
    /// 10-year minus 3-month Treasury, percentage points.
    Curve10y3m,
    /// 10-year inflation-indexed (TIPS) yield, % (H.15).
    Real10y,
    /// 10-year breakeven inflation (nominal − TIPS), %.
    Breakeven10y,
    /// Nominal broad US dollar index (H.10, released weekly).
    UsdBroad,
    /// Cboe 3-month volatility index, daily close; shown as VIX / VIX3M
    /// (the term structure).
    Vix3m,
    /// alternative.me Crypto Fear & Greed Index, 0–100, daily.
    CryptoFng,
    /// USD-pegged stablecoins outstanding (DefiLlama), $ billions, daily.
    Stablecoins,
    /// Fed balance sheet − Treasury General Account − overnight reverse
    /// repo, $ billions, weekly (Wednesday levels).
    NetLiquidity,
}

/// The FRED series [`Indicator::NetLiquidity`] is built from: total
/// assets (millions), the Treasury's account (millions), both Wednesday
/// levels from the H.4.1; overnight reverse repo (billions, daily).
const NET_LIQUIDITY_PARTS: [&str; 3] = ["WALCL", "WTREGEN", "RRPONTSYD"];

/// When a source publishes the value of day D (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Release {
    /// D + n days, 00:00 UTC.
    DaysAfter(i64),
    /// The Fed's H.15: 2 days after the first weekday after D.
    NextBusinessDay,
    /// The Fed's H.10: 2 days after the Monday following D's week.
    WeeklyMonday,
}

impl Indicator {
    pub(crate) const ALL: [Indicator; 19] = [
        Indicator::Vix,
        Indicator::Sp500,
        Indicator::HyOas,
        Indicator::Nasdaq,
        Indicator::Baa10y,
        Indicator::Stlfsi,
        Indicator::FedFunds,
        Indicator::Tbill3m,
        Indicator::Ust2y,
        Indicator::Ust10y,
        Indicator::Curve10y2y,
        Indicator::Curve10y3m,
        Indicator::Real10y,
        Indicator::Breakeven10y,
        Indicator::UsdBroad,
        Indicator::Vix3m,
        Indicator::CryptoFng,
        Indicator::Stablecoins,
        Indicator::NetLiquidity,
    ];

    /// When the source publishes a value (module docs), rounded late.
    fn release(self) -> Release {
        match self {
            Indicator::Stlfsi => Release::DaysAfter(STLFSI_KNOWN_AFTER_DAYS),
            Indicator::FedFunds
            | Indicator::Tbill3m
            | Indicator::Ust2y
            | Indicator::Ust10y
            | Indicator::Curve10y2y
            | Indicator::Curve10y3m
            | Indicator::Real10y
            | Indicator::Breakeven10y => Release::NextBusinessDay,
            Indicator::UsdBroad => Release::WeeklyMonday,
            // Published just after 00:00 UTC of the day it is stamped
            // with (`time_until_update`, checked 2026-12-15).
            Indicator::CryptoFng => Release::DaysAfter(1),
            // H.4.1: Thursday 16:30 ET for the Wednesday, Friday in a
            // holiday week: Saturday 00:00 UTC is after either.
            Indicator::NetLiquidity => Release::DaysAfter(3),
            _ => Release::DaysAfter(KNOWN_AFTER_DAYS),
        }
    }

    /// The day the source first published this series, when its history
    /// before then was computed afterwards (with hindsight: today's
    /// method and weights). ALFRED's first vintage, read 2026-12-20:
    /// `STLFSI4` replaced the earlier stress indexes on 2022-11-10 and
    /// the broad dollar index was rebuilt on 2019-02-04 (back to 2006). A
    /// value dated before this counts as known only from the day after
    /// ([`known_at`]): nobody had it before.
    fn launched(self) -> Option<&'static str> {
        match self {
            Indicator::Stlfsi => Some("2022-11-10"),
            Indicator::UsdBroad => Some("2019-02-04"),
            _ => None,
        }
    }

    /// How the source revises values already published, if it does: the
    /// cache holds today's history, so a backtest reads revised values a
    /// strategy at the time never saw (noted on every replay). Checked
    /// 2026-12-15 vs 12-20: of the FRED series only `STLFSI4` changed (1,457
    /// of 1,719 values, by ≤ 0.004); the others below revise less often.
    fn revised(self) -> Option<&'static str> {
        match self {
            Indicator::Stlfsi => Some("re-estimated every week, its whole history moving slightly"),
            Indicator::UsdBroad => Some("its trade weights are revised each year"),
            Indicator::Stablecoins => Some("DefiLlama corrects past values now and then"),
            Indicator::NetLiquidity => {
                Some("the H.4.1 and reverse-repo figures are restated now and then")
            }
            _ => None,
        }
    }

    /// The FRED series to keep as first published ([`fetch_first`]): the
    /// revised ones FRED archives. Stablecoins: DefiLlama keeps no record.
    fn first_ids(self) -> &'static [&'static str] {
        match self {
            Indicator::Stlfsi => &["STLFSI4"],
            Indicator::UsdBroad => &["DTWEXBGS"],
            Indicator::NetLiquidity => &NET_LIQUIDITY_PARTS,
            _ => &[],
        }
    }

    /// The assumed delay in words, for the backtest's note.
    fn release_text(self) -> String {
        match self.release() {
            Release::DaysAfter(1) => "1 day after the day it describes".into(),
            Release::DaysAfter(n) => format!("{n} days after the day it describes"),
            Release::NextBusinessDay => {
                "2 days after the first weekday after the day it describes".into()
            }
            Release::WeeklyMonday => "2 days after the Monday following its week".into(),
        }
    }

    /// The indicator named `key` (the cache stem: `vix`, `sp500`, …).
    pub(crate) fn from_key(key: &str) -> Option<Indicator> {
        Self::ALL.into_iter().find(|i| i.key() == key)
    }

    /// FRED's id for the series, if it is one FRED series.
    fn fred_id(self) -> Option<&'static str> {
        match self {
            Indicator::Vix
            | Indicator::Vix3m
            | Indicator::CryptoFng
            | Indicator::Stablecoins
            | Indicator::NetLiquidity => None,
            Indicator::Sp500 => Some("SP500"),
            Indicator::HyOas => Some("BAMLH0A0HYM2"),
            Indicator::Nasdaq => Some("NASDAQCOM"),
            Indicator::Baa10y => Some("BAA10Y"),
            Indicator::Stlfsi => Some("STLFSI4"),
            Indicator::FedFunds => Some("DFF"),
            Indicator::Tbill3m => Some("DTB3"),
            Indicator::Ust2y => Some("DGS2"),
            Indicator::Ust10y => Some("DGS10"),
            Indicator::Curve10y2y => Some("T10Y2Y"),
            Indicator::Curve10y3m => Some("T10Y3M"),
            Indicator::Real10y => Some("DFII10"),
            Indicator::Breakeven10y => Some("T10YIE"),
            Indicator::UsdBroad => Some("DTWEXBGS"),
        }
    }

    /// Shown as % above or below its own 200-day average (an index level
    /// means little on its own).
    fn vs_average(self) -> bool {
        matches!(self, Indicator::Sp500 | Indicator::Nasdaq)
    }

    /// Cache file stem and the page's key.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Indicator::Vix => "vix",
            Indicator::Sp500 => "sp500",
            Indicator::HyOas => "hy_oas",
            Indicator::Nasdaq => "nasdaq",
            Indicator::Baa10y => "baa10y",
            Indicator::Stlfsi => "stlfsi",
            Indicator::FedFunds => "fed_funds",
            Indicator::Tbill3m => "tbill_3m",
            Indicator::Ust2y => "ust_2y",
            Indicator::Ust10y => "ust_10y",
            Indicator::Curve10y2y => "curve_10y2y",
            Indicator::Curve10y3m => "curve_10y3m",
            Indicator::Real10y => "real_10y",
            Indicator::Breakeven10y => "breakeven_10y",
            Indicator::UsdBroad => "usd_broad",
            Indicator::Vix3m => "vix3m",
            Indicator::CryptoFng => "crypto_fng",
            Indicator::Stablecoins => "stablecoins",
            Indicator::NetLiquidity => "net_liquidity",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Indicator::Vix => "VIX",
            Indicator::Sp500 => "S&P 500 vs 200-day average",
            Indicator::HyOas => "US high-yield spread",
            Indicator::Nasdaq => "Nasdaq Composite vs 200-day average",
            Indicator::Baa10y => "Baa corporate spread over 10-year Treasury",
            Indicator::Stlfsi => "St. Louis Fed Financial Stress Index",
            Indicator::FedFunds => "Effective fed funds rate",
            Indicator::Tbill3m => "3-month Treasury bill",
            Indicator::Ust2y => "2-year Treasury yield",
            Indicator::Ust10y => "10-year Treasury yield",
            Indicator::Curve10y2y => "Yield curve, 10-year minus 2-year",
            Indicator::Curve10y3m => "Yield curve, 10-year minus 3-month",
            Indicator::Real10y => "10-year real yield (TIPS)",
            Indicator::Breakeven10y => "10-year breakeven inflation",
            Indicator::UsdBroad => "Broad US dollar index",
            Indicator::Vix3m => "VIX term structure (VIX / VIX3M)",
            Indicator::CryptoFng => "Crypto Fear & Greed",
            Indicator::Stablecoins => "Stablecoin supply (USD-pegged)",
            Indicator::NetLiquidity => "Fed net liquidity",
        }
    }

    /// What the shown value is measured in.
    pub(crate) fn unit(self) -> &'static str {
        match self {
            Indicator::Vix => "points",
            Indicator::Sp500 | Indicator::Nasdaq => "% vs average",
            Indicator::HyOas | Indicator::Baa10y => "%",
            Indicator::Stlfsi => "index (0 = normal)",
            Indicator::FedFunds
            | Indicator::Tbill3m
            | Indicator::Ust2y
            | Indicator::Ust10y
            | Indicator::Real10y
            | Indicator::Breakeven10y => "%",
            Indicator::Curve10y2y | Indicator::Curve10y3m => "points",
            Indicator::UsdBroad => "index (Jan 2006 = 100)",
            Indicator::Vix3m => "ratio",
            Indicator::CryptoFng => "0–100",
            Indicator::Stablecoins | Indicator::NetLiquidity => "$ billion",
        }
    }

    /// What the shown value means and the usual reading of it: plain
    /// rules of thumb, context only (the page's tooltip). Not a signal:
    /// any level can persist, and the thresholds here are not backtested.
    pub(crate) fn about(self) -> &'static str {
        match self {
            Indicator::Vix => {
                "Expected S&P 500 volatility over the next 30 days, annualized, \
                 from option prices. Divide by 3.5 for a one-month move: 20 ≈ ±6%. \
                 Under 15 calm, about 20 the long-run norm, over 30 fear \
                 (closing peaks 81 in 2008, 83 in 2020). Spikes tend to fade."
            }
            Indicator::Sp500 => {
                "How far the S&P 500 is above (+) or below (−) its average of the \
                 last 200 closes. Above 0 = long-term uptrend; below 0 = downtrend, \
                 where most large bear markets spent their time. Crosses near 0 \
                 whipsaw."
            }
            Indicator::HyOas => {
                "Extra yield junk bonds pay over Treasuries. Around 5% is the \
                 long-run norm; under 4% = tight, lenders relaxed; over 6% = credit \
                 stress (about 11% in 2020, 20% in 2008). Rising fast matters more \
                 than the level."
            }
            Indicator::Nasdaq => {
                "The Nasdaq Composite against its 200-day average, read like the \
                 S&P 500 one; tech-heavy, so it swings wider. Kept for history \
                 before 2016."
            }
            Indicator::Baa10y => {
                "Yield of medium-grade (Baa) corporate bonds over the 10-year \
                 Treasury. About 2–2.5% in normal years, over 3% = credit stress \
                 (near 6% in late 2008). Stand-in for the high-yield spread \
                 before 2023."
            }
            Indicator::Stlfsi => {
                "18 weekly market series (rates, spreads, volatility) combined; \
                 0 = average stress since 1994. Below 0 calmer than usual, above \
                 0 more stressed, above 1 clearly elevated."
            }
            Indicator::FedFunds => {
                "The overnight rate banks lend reserves at, set by the Fed's \
                 target range: the price of cash. Moves in steps at Fed \
                 meetings; cuts usually come when growth weakens."
            }
            Indicator::Tbill3m => {
                "Yield of 3-month Treasury bills: what idle cash earns with \
                 almost no risk. A strategy holding cash forgoes this, so it is \
                 the bar any return should clear (about 5% in 2023–24, near 0 \
                 in 2009–15 and 2020–21)."
            }
            Indicator::Ust2y => {
                "2-year Treasury yield: where the market expects the Fed's rate \
                 over the next two years. Falls ahead of cuts, rises ahead of \
                 hikes."
            }
            Indicator::Ust10y => {
                "10-year Treasury yield: the long-term rate mortgages and \
                 company valuations key off. Rising fast tends to weigh on \
                 long-duration assets (tech, growth)."
            }
            Indicator::Curve10y2y => {
                "10-year minus 2-year yield. Below 0 (inverted) has preceded \
                 every US recession since the 1970s, usually by a year or more, \
                 with false alarms; the recession often starts after it turns \
                 back up. Few episodes: weak evidence for timing trades."
            }
            Indicator::Curve10y3m => {
                "10-year minus 3-month yield: the Fed's preferred inversion \
                 measure, read like 10y−2y. Inverted from late 2022 into 2024 \
                 without a recession by then."
            }
            Indicator::Real10y => {
                "10-year yield after expected inflation (TIPS). High real \
                 yields make holding anything without a yield (gold, \
                 crypto, cash-burning firms) costlier; below 0 in 2020–21."
            }
            Indicator::Breakeven10y => {
                "Inflation the bond market expects over 10 years (nominal \
                 minus TIPS yield). About 2–2.5% is anchored; above 3% \
                 inflation worry, below 1.5% deflation worry."
            }
            Indicator::UsdBroad => {
                "The dollar against a trade-weighted basket of currencies. A \
                 rising dollar tightens conditions worldwide and has tended to \
                 weigh on commodities and crypto. Released weekly."
            }
            Indicator::Vix3m => {
                "1-month expected volatility (VIX) over 3-month (VIX3M). \
                 Normally below 1: calm markets price more risk further out. \
                 Above 1 (inverted) = traders pay up for protection now, a \
                 stress sign (2008, 2011, 2015, 2018, 2020, 2022); it usually \
                 flips back within weeks. Strategies get the VIX3M level and \
                 divide vix by it themselves."
            }
            Indicator::CryptoFng => {
                "Crypto sentiment from Bitcoin volatility, momentum and volume, \
                 social media, Bitcoin dominance and search trends: 0 = extreme \
                 fear, 100 = extreme greed. Often read contrarian: extreme fear \
                 came near the 2020 and 2022 lows, greed near tops, but either \
                 can last for weeks. Source: alternative.me."
            }
            Indicator::Stablecoins => {
                "Dollars parked inside crypto as USD stablecoins (USDT, USDC, \
                 …). Growing = new money arriving that can buy coins; shrinking \
                 (2022) = money leaving. A slow liquidity gauge, not a timing \
                 signal. DefiLlama corrects past values now and then, so old \
                 readings can shift slightly."
            }
            Indicator::NetLiquidity => {
                "The Fed's balance sheet minus the Treasury's cash account and \
                 overnight reverse repos: the reserves actually left in markets. \
                 Rose with risk assets in 2020–21, fell through the 2022 \
                 tightening. A popular crypto macro gauge; the link is loose \
                 and argued. Weekly (Wednesday levels, out Thursday)."
            }
        }
    }

    pub(crate) fn source(self) -> &'static str {
        match self {
            Indicator::Vix => "Cboe VIX_History.csv",
            Indicator::Sp500 => "FRED SP500",
            Indicator::HyOas => "FRED BAMLH0A0HYM2 (ICE BofA)",
            Indicator::Nasdaq => "FRED NASDAQCOM (stands in for the S&P 500 before 2016)",
            Indicator::Baa10y => "FRED BAA10Y (stands in for the high-yield spread before 2023)",
            Indicator::Stlfsi => "FRED STLFSI4 (weekly)",
            Indicator::FedFunds => "FRED DFF (Fed H.15)",
            Indicator::Tbill3m => "FRED DTB3 (Fed H.15)",
            Indicator::Ust2y => "FRED DGS2 (Fed H.15)",
            Indicator::Ust10y => "FRED DGS10 (Fed H.15)",
            Indicator::Curve10y2y => "FRED T10Y2Y",
            Indicator::Curve10y3m => "FRED T10Y3M",
            Indicator::Real10y => "FRED DFII10 (Fed H.15)",
            Indicator::Breakeven10y => "FRED T10YIE",
            Indicator::UsdBroad => "FRED DTWEXBGS (Fed H.10, weekly)",
            Indicator::Vix3m => "Cboe VIX3M_History.csv",
            Indicator::CryptoFng => "alternative.me Crypto Fear & Greed Index",
            Indicator::Stablecoins => "DefiLlama stablecoins (totalCirculatingUSD)",
            Indicator::NetLiquidity => {
                "FRED WALCL − WTREGEN − RRPONTSYD (Fed H.4.1, NY Fed; weekly)"
            }
        }
    }

    /// What to download, in the order [`Indicator::parse`] reads them.
    fn urls(self, s: &Sources) -> Vec<String> {
        let fred = |id: &str| format!("{}/graph/fredgraph.csv?id={id}", s.fred);
        let cboe = |file: &str| format!("{}/api/global/us_indices/daily_prices/{file}", s.cboe);
        match self {
            Indicator::Vix => vec![cboe("VIX_History.csv")],
            Indicator::Vix3m => vec![cboe("VIX3M_History.csv")],
            Indicator::CryptoFng => vec![format!("{}/fng/?limit=0&format=json", s.alternative)],
            Indicator::Stablecoins => vec![format!("{}/stablecoincharts/all", s.llama)],
            Indicator::NetLiquidity => NET_LIQUIDITY_PARTS.iter().map(|id| fred(id)).collect(),
            _ => vec![fred(self.fred_id().unwrap_or_default())],
        }
    }

    /// The downloaded files' rows as (YYYY-MM-DD, value). A header or
    /// shape that isn't the expected one is an error: a changed format
    /// must not be read as numbers from the wrong column.
    fn parse(self, bodies: &[String]) -> anyhow::Result<Vec<(String, Decimal)>> {
        let body = |i: usize| bodies.get(i).map_or("", String::as_str);
        match self {
            Indicator::Vix | Indicator::Vix3m => parse_cboe(body(0)),
            Indicator::CryptoFng => parse_fng(body(0)),
            Indicator::Stablecoins => parse_stablecoins(body(0)),
            Indicator::NetLiquidity => net_liquidity(
                &parse_fred(body(0), NET_LIQUIDITY_PARTS[0])?,
                &parse_fred(body(1), NET_LIQUIDITY_PARTS[1])?,
                &parse_fred(body(2), NET_LIQUIDITY_PARTS[2])?,
            ),
            _ => parse_fred(body(0), self.fred_id().unwrap_or_default()),
        }
    }
}

/// Env var naming a FRED API key (optional; free from fred.stlouisfed.org).
/// With it, the revised FRED series are also kept as first published
/// ([`fetch_first`]).
pub(crate) const FRED_KEY_ENV: &str = "FRED_API_KEY";

/// A FRED API key: 32 lowercase letters or digits (FRED's form, checked so
/// nothing else lands in a URL). Never shown: `Debug` hides it and the
/// URLs it goes into are never put in an error.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct FredKey(String);

impl FredKey {
    /// The key in `s`, if it has FRED's form.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        (s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
        .then(|| Self(s.to_owned()))
    }

    /// The key from [`FRED_KEY_ENV`]: unset or empty = none; set but not a
    /// key = none, warned (without the value).
    fn from_env() -> Option<Self> {
        let v = std::env::var(FRED_KEY_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())?;
        let key = Self::parse(&v);
        if key.is_none() {
            tracing::warn!(
                "{FRED_KEY_ENV} is set but isn't a FRED key (32 lowercase letters or digits); ignored"
            );
        }
        key
    }
}

impl std::fmt::Debug for FredKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FredKey(hidden)")
    }
}

/// Base URLs (tests point them at a local server).
#[derive(Clone, Debug)]
pub(crate) struct Sources {
    pub(crate) cboe: String,
    pub(crate) fred: String,
    /// FRED's API (first releases; needs `fred_key`).
    pub(crate) fred_api: String,
    /// From [`FRED_KEY_ENV`] by default; none = today's values only.
    pub(crate) fred_key: Option<FredKey>,
    /// The Crypto Fear & Greed API.
    pub(crate) alternative: String,
    /// DefiLlama's stablecoin API.
    pub(crate) llama: String,
}

impl Sources {
    /// Every source at one base (tests: a local server).
    #[cfg(test)]
    pub(crate) fn at(base: &str) -> Self {
        Self {
            cboe: base.into(),
            fred: base.into(),
            fred_api: base.into(),
            fred_key: None,
            alternative: base.into(),
            llama: base.into(),
        }
    }
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            // cdn.cboe.com redirects here (307, 2026-12-15).
            cboe: "https://cdn-api.cboe.com".into(),
            fred: "https://fred.stlouisfed.org".into(),
            fred_api: "https://api.stlouisfed.org".into(),
            fred_key: FredKey::from_env(),
            alternative: "https://api.alternative.me".into(),
            llama: "https://stablecoins.llama.fi".into(),
        }
    }
}

/// A checked `YYYY-MM-DD` (the cache's and FRED's form).
fn day(s: &str) -> anyhow::Result<String> {
    if s.len() != 10 {
        bail!("date {s:?}: want YYYY-MM-DD");
    }
    crate::date::parse(s)?;
    Ok(s.to_owned())
}

/// An exact decimal from text (never through a float: invariant 1 style,
/// though these are not money).
fn number(s: &str) -> anyhow::Result<Decimal> {
    Decimal::from_str(s.trim())
        .map(|d| d.normalize())
        .map_err(|e| anyhow::anyhow!("value {s:?}: {e}"))
}

/// Cboe: `DATE,OPEN,HIGH,LOW,CLOSE`, dates `MM/DD/YYYY`; the close is kept.
fn parse_cboe(body: &str) -> anyhow::Result<Vec<(String, Decimal)>> {
    let mut lines = body.lines();
    let header = lines.next().unwrap_or_default().trim();
    if header != "DATE,OPEN,HIGH,LOW,CLOSE" {
        bail!("unexpected Cboe header {header:?}");
    }
    let mut out = Vec::new();
    for (i, line) in lines.enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let row = || format!("Cboe row {}: {line:?}", i + 2);
        let cols: Vec<&str> = line.split(',').collect();
        let [date, _, _, _, close] = cols.as_slice() else {
            bail!("{}: want 5 columns", row());
        };
        let parts: Vec<&str> = date.split('/').collect();
        let [m, d, y] = parts.as_slice() else {
            bail!("{}: want MM/DD/YYYY", row());
        };
        let date = day(&format!("{y}-{m}-{d}")).with_context(row)?;
        out.push((date, number(close).with_context(row)?));
    }
    Ok(out)
}

/// FRED `fredgraph.csv`: `observation_date,<ID>`; a holiday's value is
/// `.` or empty and is skipped (no observation that day).
fn parse_fred(body: &str, id: &str) -> anyhow::Result<Vec<(String, Decimal)>> {
    let mut lines = body.lines();
    let header = lines.next().unwrap_or_default().trim();
    let want = format!("observation_date,{id}");
    // Older FRED files said DATE.
    if header != want && header != format!("DATE,{id}") {
        bail!("unexpected FRED header {header:?} (want {want:?})");
    }
    let mut out = Vec::new();
    for (i, line) in lines.enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let row = || format!("FRED {id} row {}: {line:?}", i + 2);
        let Some((date, value)) = line.split_once(',') else {
            bail!("{}: want 2 columns", row());
        };
        let value = value.trim();
        if value.is_empty() || value == "." {
            continue;
        }
        out.push((
            day(date).with_context(row)?,
            number(value).with_context(row)?,
        ));
    }
    Ok(out)
}

/// UTC day of a Unix time in seconds given as text (or a JSON number).
fn unix_day(v: &serde_json::Value) -> anyhow::Result<String> {
    let secs = match v {
        serde_json::Value::String(s) => s.parse::<i64>().ok(),
        serde_json::Value::Number(n) => n.as_i64(),
        _ => None,
    }
    .with_context(|| format!("timestamp {v}: want Unix seconds"))?;
    let ms = secs
        .checked_mul(1000)
        .with_context(|| format!("timestamp {secs}"))?;
    Ok(crate::date::format(bot_core::Timestamp::from_millis(ms))[..10].to_owned())
}

/// alternative.me `/fng/`: `{"data": [{"value": "25", "timestamp":
/// "<unix s>", …}], "metadata": {"error": null}}`, newest first.
fn parse_fng(body: &str) -> anyhow::Result<Vec<(String, Decimal)>> {
    let v: serde_json::Value = serde_json::from_str(body).context("Fear & Greed: not JSON")?;
    if let Some(e) = v["metadata"]["error"].as_str() {
        bail!("Fear & Greed API error: {e}");
    }
    let rows = v["data"].as_array().context("Fear & Greed: no data list")?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let value = r["value"]
            .as_str()
            .with_context(|| format!("Fear & Greed row {r}: value not text"))?;
        out.push((unix_day(&r["timestamp"])?, number(value)?));
    }
    out.sort();
    Ok(out)
}

/// DefiLlama `stablecoincharts/all`: `[{"date": "<unix s>",
/// "totalCirculatingUSD": {"peggedUSD": 1.2e11, …}}, …]`. The USD-pegged
/// total, read from its JSON text (never through a float), in billions.
fn parse_stablecoins(body: &str) -> anyhow::Result<Vec<(String, Decimal)>> {
    #[derive(serde::Deserialize)]
    struct Point<'a> {
        date: serde_json::Value,
        #[serde(rename = "totalCirculatingUSD", borrow)]
        total: BTreeMap<&'a str, &'a serde_json::value::RawValue>,
    }
    let points: Vec<Point> = serde_json::from_str(body).context("stablecoins: unexpected JSON")?;
    let billion = Decimal::from(1_000_000_000);
    let mut out = Vec::with_capacity(points.len());
    for p in points {
        let day = unix_day(&p.date)?;
        let Some(raw) = p.total.get("peggedUSD") else {
            bail!("stablecoins {day}: no peggedUSD total");
        };
        let text = raw.get();
        let usd = Decimal::from_str(text)
            .or_else(|_| Decimal::from_scientific(text))
            .map_err(|e| anyhow::anyhow!("stablecoins {day}: {text:?}: {e}"))?;
        out.push((day, (usd / billion).normalize()));
    }
    Ok(out)
}

/// Net liquidity per Wednesday of `walcl` (millions): minus the Treasury
/// account of the same day (millions; a day without one is skipped) and
/// the newest reverse-repo value at or before it (billions; none yet:
/// skipped), in billions.
fn net_liquidity(
    walcl: &[(String, Decimal)],
    tga: &[(String, Decimal)],
    rrp: &[(String, Decimal)],
) -> anyhow::Result<Vec<(String, Decimal)>> {
    let tga: BTreeMap<&str, Decimal> = tga.iter().map(|(d, v)| (d.as_str(), *v)).collect();
    let rrp: BTreeMap<&str, Decimal> = rrp.iter().map(|(d, v)| (d.as_str(), *v)).collect();
    let thousand = Decimal::from(1000);
    let out: Vec<(String, Decimal)> = walcl
        .iter()
        .filter_map(|(d, assets)| {
            let account = tga.get(d.as_str())?;
            let (_, repo) = rrp.range(..=d.as_str()).next_back()?;
            Some((
                d.clone(),
                ((*assets - *account) / thousand - *repo).normalize(),
            ))
        })
        .collect();
    if out.is_empty() {
        bail!("net liquidity: no Wednesday with all three parts");
    }
    Ok(out)
}

/// `<data_dir>/macro/<key>.csv`.
pub(crate) fn cache_path(data_dir: &Path, ind: Indicator) -> PathBuf {
    data_dir.join("macro").join(format!("{}.csv", ind.key()))
}

/// Every cached row, by date. Nothing cached = empty; a row that doesn't
/// read back (hand edit, truncation) is an error, never skipped.
pub(crate) fn read_cache(
    data_dir: &Path,
    ind: Indicator,
) -> anyhow::Result<BTreeMap<String, Decimal>> {
    read_rows(&cache_path(data_dir, ind))
}

/// `<data_dir>/macro/first/<key>.csv`: the series as first published
/// ([`fetch_first`]), same format as the cache.
pub(crate) fn first_path(data_dir: &Path, ind: Indicator) -> PathBuf {
    data_dir
        .join("macro")
        .join("first")
        .join(format!("{}.csv", ind.key()))
}

/// The first-release rows of `ind`, by date; none fetched = empty.
pub(crate) fn read_first(
    data_dir: &Path,
    ind: Indicator,
) -> anyhow::Result<BTreeMap<String, Decimal>> {
    read_rows(&first_path(data_dir, ind))
}

/// A `date,value` file's rows (missing file = empty; a bad row = error).
fn read_rows(path: &Path) -> anyhow::Result<BTreeMap<String, Decimal>> {
    let path = path.to_path_buf();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    let mut lines = text.lines();
    if lines.next() != Some("date,value") {
        bail!("{}: unexpected header", path.display());
    }
    let mut out = BTreeMap::new();
    for (i, line) in lines.enumerate() {
        let at = || format!("{}:{}", path.display(), i + 2);
        let Some((d, v)) = line.split_once(',') else {
            bail!("{}: want date,value", at());
        };
        out.insert(day(d).with_context(at)?, number(v).with_context(at)?);
    }
    Ok(out)
}

/// Writes the whole series (temp file, then rename: a crash leaves the old
/// file, not half of a new one).
fn write_cache(
    data_dir: &Path,
    ind: Indicator,
    rows: &BTreeMap<String, Decimal>,
) -> anyhow::Result<()> {
    write_rows(&cache_path(data_dir, ind), rows)
}

/// Writes a `date,value` file whole (temp file, then rename).
fn write_rows(path: &Path, rows: &BTreeMap<String, Decimal>) -> anyhow::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
    let mut text = String::from("date,value\n");
    for (d, v) in rows {
        text.push_str(&format!("{d},{v}\n"));
    }
    let tmp = path.with_extension("csv.tmp");
    std::fs::write(&tmp, text).with_context(|| tmp.display().to_string())?;
    std::fs::rename(&tmp, path).with_context(|| path.display().to_string())?;
    Ok(())
}

/// What one fetch did to the cache.
#[derive(Debug, PartialEq)]
pub(crate) struct Update {
    /// Rows downloaded that were new or changed (revised) values.
    pub(crate) changed: usize,
    /// Rows in the cache now.
    pub(crate) total: usize,
    /// Newest row.
    pub(crate) latest: Option<(String, Decimal)>,
}

/// Folds downloaded rows into the cache: the download wins on a date both
/// have (sources revise), rows only the cache has are kept (FRED's window
/// rolls; the cache shouldn't lose what has rolled out of it).
pub(crate) fn merge(
    data_dir: &Path,
    ind: Indicator,
    rows: Vec<(String, Decimal)>,
) -> anyhow::Result<Update> {
    let mut cache = read_cache(data_dir, ind)?;
    let mut changed = 0;
    for (d, v) in rows {
        if cache.get(&d) != Some(&v) {
            changed += 1;
            cache.insert(d, v);
        }
    }
    if changed > 0 {
        write_cache(data_dir, ind, &cache)?;
    }
    Ok(Update {
        changed,
        total: cache.len(),
        latest: cache.iter().next_back().map(|(d, v)| (d.clone(), *v)),
    })
}

/// An HTTP client for the sources: bounded, with a plain product name as
/// User-Agent (nothing about the user).
pub(crate) fn client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .user_agent(concat!("trade-bot/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// Downloads one indicator and merges it into the cache. With a FRED key
/// its FRED series come through the API (today's vintage), else from
/// `fredgraph.csv`.
pub(crate) async fn fetch(
    http: &reqwest::Client,
    sources: &Sources,
    data_dir: &Path,
    ind: Indicator,
) -> anyhow::Result<Update> {
    let parts = fred_parts(ind);
    if sources.fred_key.is_some() && !parts.is_empty() {
        let mut got = Vec::new();
        for id in &parts {
            got.push(fred_current(http, sources, id).await?);
        }
        let rows = from_parts(ind, &got)?;
        if rows.is_empty() {
            bail!("{}: no observations (FRED API)", ind.key());
        }
        return merge(data_dir, ind, rows);
    }
    let urls = ind.urls(sources);
    let mut bodies = Vec::with_capacity(urls.len());
    for url in &urls {
        let res = http.get(url).send().await.with_context(|| url.clone())?;
        let status = res.status();
        if !status.is_success() {
            bail!("{url}: HTTP {status}");
        }
        bodies.push(res.text().await.with_context(|| url.clone())?);
    }
    let rows = ind.parse(&bodies)?;
    if rows.is_empty() {
        bail!("{}: no observations", urls.join(", "));
    }
    merge(data_dir, ind, rows)
}

/// One row of FRED's API answer for `series/observations`: the day, the
/// first vintage of the period the value held in (`realtime_start`), and
/// the value (`None`: `.`, no value in that vintage).
#[derive(Debug, PartialEq)]
struct ApiRow {
    date: String,
    realtime_start: String,
    value: Option<Decimal>,
}

/// FRED's API answer for `series/observations`: `{"observations":
/// [{"date", "value", "realtime_start", ..}], "count", ..}`, values as text
/// (`.` = none), or `{"error_code", "error_message"}`. Returns the rows and
/// the total count the API reports (for paging).
fn parse_fred_api(body: &str, id: &str) -> anyhow::Result<(Vec<ApiRow>, usize)> {
    let v: serde_json::Value =
        serde_json::from_str(body).with_context(|| format!("FRED API {id}: not JSON"))?;
    if let Some(msg) = v["error_message"].as_str() {
        bail!("FRED API {id}: {msg}");
    }
    let obs = v["observations"]
        .as_array()
        .with_context(|| format!("FRED API {id}: no observations list"))?;
    let count = v["count"]
        .as_u64()
        .and_then(|c| usize::try_from(c).ok())
        .with_context(|| format!("FRED API {id}: no count"))?;
    let mut out = Vec::with_capacity(obs.len());
    for o in obs {
        let (Some(d), Some(rs), Some(value)) = (
            o["date"].as_str(),
            o["realtime_start"].as_str(),
            o["value"].as_str(),
        ) else {
            bail!("FRED API {id}: observation {o}: want date, realtime_start and value as text");
        };
        let value = match value.trim() {
            "." | "" => None,
            v => Some(number(v)?),
        };
        out.push(ApiRow {
            date: day(d)?,
            realtime_start: day(rs)?,
            value,
        });
    }
    Ok((out, count))
}

/// Rows per FRED API request (its maximum).
const FRED_API_LIMIT: usize = 100_000;
/// Vintage dates per request: FRED refuses a real-time period holding more
/// than 2,000 (RRPONTSYD has 2,667, checked 2026-12-20).
const VINTAGE_WINDOW: usize = 1_900;

/// GET `<fred_api>/fred/<path>?<query>&file_type=json&api_key=..`, the body
/// as text. Errors never carry the URL (it holds the key).
async fn fred_api_get(
    http: &reqwest::Client,
    sources: &Sources,
    path: &str,
    query: &str,
) -> anyhow::Result<String> {
    let key = sources
        .fred_key
        .as_ref()
        .with_context(|| format!("FRED's API needs a key in {FRED_KEY_ENV}"))?;
    let url = format!(
        "{}/fred/{path}?{query}&file_type=json&api_key={}",
        sources.fred_api, key.0
    );
    let res = http
        .get(&url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    res.text()
        .await
        .map_err(reqwest::Error::without_url)
        .map_err(Into::into)
}

/// Every page of `series/observations` for `id` with `query` (offset
/// paging, [`FRED_API_LIMIT`] rows each).
async fn fred_api_rows(
    http: &reqwest::Client,
    sources: &Sources,
    id: &str,
    query: &str,
) -> anyhow::Result<Vec<ApiRow>> {
    let mut rows = Vec::new();
    let mut offset = 0;
    loop {
        let body = fred_api_get(
            http,
            sources,
            "series/observations",
            &format!("series_id={id}&{query}&limit={FRED_API_LIMIT}&offset={offset}"),
        )
        .await
        .with_context(|| format!("FRED API {id}"))?;
        let (page, count) = parse_fred_api(&body, id)?;
        let got = page.len();
        rows.extend(page);
        offset += FRED_API_LIMIT;
        if got == 0 || offset >= count {
            return Ok(rows);
        }
    }
}

/// `id`'s values as published today (FRED's current vintage) through the
/// API: what `fredgraph.csv` serves, without its host (which answered 403
/// to every series on 2026-12-20 while the API worked).
async fn fred_current(
    http: &reqwest::Client,
    sources: &Sources,
    id: &str,
) -> anyhow::Result<Vec<(String, Decimal)>> {
    Ok(fred_api_rows(http, sources, id, "output_type=1")
        .await?
        .into_iter()
        .filter_map(|r| r.value.map(|v| (r.date, v)))
        .collect())
}

/// `id`'s values as first published: every vintage's values
/// (`output_type=1`: each value with the first vintage it held in), the
/// earliest per day kept. Asked in windows of [`VINTAGE_WINDOW`] vintage
/// dates (`series/vintagedates`), oldest first: a day first published in a
/// window shows there from its real first vintage, and a later window
/// only repeats it (its period clipped to the window's start), so the
/// earliest start wins. Days older than FRED's archive come as its first
/// vintage (the earliest copy kept). A `.` (no value then) isn't a release.
/// Values come in today's units ([`in_todays_units`]).
async fn first_releases(
    http: &reqwest::Client,
    sources: &Sources,
    id: &str,
    window: usize,
) -> anyhow::Result<Vec<(String, Decimal)>> {
    let body = fred_api_get(
        http,
        sources,
        "series/vintagedates",
        &format!("series_id={id}&limit=10000"),
    )
    .await
    .with_context(|| format!("FRED API {id} vintage dates"))?;
    let v: serde_json::Value = serde_json::from_str(&body)
        .with_context(|| format!("FRED API {id} vintage dates: not JSON"))?;
    if let Some(msg) = v["error_message"].as_str() {
        bail!("FRED API {id} vintage dates: {msg}");
    }
    let dates: Vec<String> = v["vintage_dates"]
        .as_array()
        .with_context(|| format!("FRED API {id}: no vintage_dates list"))?
        .iter()
        .map(|d| {
            d.as_str()
                .with_context(|| format!("FRED API {id}: vintage date {d}"))
                .and_then(day)
        })
        .collect::<anyhow::Result<_>>()?;
    anyhow::ensure!(!dates.is_empty(), "FRED API {id}: no vintages");
    let mut first: BTreeMap<String, (String, Decimal)> = BTreeMap::new();
    for w in dates.chunks(window.max(1)) {
        let (from, to) = (&w[0], &w[w.len() - 1]);
        let rows = fred_api_rows(
            http,
            sources,
            id,
            &format!("output_type=1&realtime_start={from}&realtime_end={to}"),
        )
        .await?;
        for r in rows {
            let Some(value) = r.value else { continue };
            match first.get(&r.date) {
                Some((start, _)) if *start <= r.realtime_start => {}
                _ => {
                    first.insert(r.date, (r.realtime_start, value));
                }
            }
        }
    }
    in_todays_units(id, first, &units_periods(http, sources, id).await?)
}

/// The power of ten a FRED units label scales by (`Millions of U.S.
/// Dollars` → 10⁶), `None` without a scale word (an index, a percent).
fn unit_scale(units: &str) -> Option<Decimal> {
    let u = units.to_ascii_lowercase();
    [
        ("thousands", 1_000i64),
        ("millions", 1_000_000),
        ("billions", 1_000_000_000),
        ("trillions", 1_000_000_000_000),
    ]
    .into_iter()
    .find(|(w, _)| u.contains(w))
    .map(|(_, f)| Decimal::from(f))
}

/// First releases (day → (first vintage, value)) put in today's units:
/// `periods` = the series' (realtime start, end, units label) from
/// `fred/series`, oldest first, the last being today's. A value whose
/// vintage counted in another scale word is rescaled (WTREGEN: billions
/// until 2025-11-12, millions since, checked 2026-12-20: its 2020-07-29
/// first release 1,816.687 = 1,816,687 today); labels without a scale word
/// on both sides count as the same unit (FRED rewords them: "Index Jan 2,
/// 2006=100" → "Index Jan 2006=100"); one with and one without, or a
/// vintage no period covers: refused, never guessed.
fn in_todays_units(
    id: &str,
    first: BTreeMap<String, (String, Decimal)>,
    periods: &[(String, String, String)],
) -> anyhow::Result<Vec<(String, Decimal)>> {
    let Some((_, _, now)) = periods.last() else {
        bail!("FRED API {id}: no units");
    };
    let now_scale = unit_scale(now);
    first
        .into_iter()
        .map(|(d, (start, v))| {
            let Some((_, _, then)) = periods
                .iter()
                .find(|(a, b, _)| a.as_str() <= start.as_str() && start.as_str() <= b.as_str())
            else {
                bail!("FRED API {id}: no units for vintage {start}");
            };
            let v = match (unit_scale(then), now_scale) {
                (Some(a), Some(b)) => (v * a / b).normalize(),
                (None, None) => v,
                _ => bail!("FRED API {id}: units changed from {then:?} to {now:?}"),
            };
            Ok((d, v))
        })
        .collect()
}

/// The series' units per real-time period (`fred/series` over all of
/// them), oldest first.
async fn units_periods(
    http: &reqwest::Client,
    sources: &Sources,
    id: &str,
) -> anyhow::Result<Vec<(String, String, String)>> {
    let body = fred_api_get(
        http,
        sources,
        "series",
        &format!("series_id={id}&realtime_start=1776-07-04&realtime_end=9999-12-31"),
    )
    .await
    .with_context(|| format!("FRED API {id} series"))?;
    let v: serde_json::Value =
        serde_json::from_str(&body).with_context(|| format!("FRED API {id} series: not JSON"))?;
    if let Some(msg) = v["error_message"].as_str() {
        bail!("FRED API {id} series: {msg}");
    }
    let mut out = Vec::new();
    for s in v["seriess"]
        .as_array()
        .with_context(|| format!("FRED API {id}: no seriess list"))?
    {
        let (Some(a), Some(b), Some(u)) = (
            s["realtime_start"].as_str(),
            s["realtime_end"].as_str(),
            s["units"].as_str(),
        ) else {
            bail!("FRED API {id}: series entry {s}");
        };
        out.push((day(a)?, day(b)?, u.to_owned()));
    }
    out.sort();
    Ok(out)
}

/// The FRED series `ind` is built from, in [`Indicator::parse`]'s order;
/// empty for other sources.
fn fred_parts(ind: Indicator) -> Vec<&'static str> {
    match ind {
        Indicator::NetLiquidity => NET_LIQUIDITY_PARTS.to_vec(),
        _ => ind.fred_id().into_iter().collect(),
    }
}

/// `ind`'s rows from its FRED parts' rows.
fn from_parts(
    ind: Indicator,
    parts: &[Vec<(String, Decimal)>],
) -> anyhow::Result<Vec<(String, Decimal)>> {
    match (ind, parts) {
        (Indicator::NetLiquidity, [a, b, c]) => net_liquidity(a, b, c),
        (_, [one]) => Ok(one.clone()),
        _ => bail!("{}: want its FRED parts", ind.key()),
    }
}

/// How long a first-release file counts as current: first releases never
/// change once out, only new days join (weekly or daily), and a full
/// download takes ~30 s (stlfsi's every vintage: 329k rows, 2026-12-20).
const FIRST_FRESH: Duration = Duration::from_secs(24 * 3600);

/// Whether `ind`'s first-release file was written less than
/// [`FIRST_FRESH`] before `now` (no file: not fresh; stamped after `now`,
/// clock skew: fresh).
fn first_fresh(data_dir: &Path, ind: Indicator, now: std::time::SystemTime) -> bool {
    std::fs::metadata(first_path(data_dir, ind))
        .and_then(|m| m.modified())
        .ok()
        .map(|t| now.duration_since(t).unwrap_or_default())
        .is_some_and(|age| age < FIRST_FRESH)
}

/// Downloads `ind`'s FRED series as first published ([`first_releases`])
/// and writes them to [`first_path`], whole. A backtest then reads those
/// instead of today's revised values ([`events`]). Needs a key; a series
/// without revisions to undo (`first_ids` empty) is refused. Returns the
/// rows written.
pub(crate) async fn fetch_first(
    http: &reqwest::Client,
    sources: &Sources,
    data_dir: &Path,
    ind: Indicator,
) -> anyhow::Result<usize> {
    anyhow::ensure!(
        sources.fred_key.is_some(),
        "first releases need a FRED API key in {FRED_KEY_ENV}"
    );
    anyhow::ensure!(
        !ind.first_ids().is_empty(),
        "{}: no first releases to fetch",
        ind.key()
    );
    let mut parts = Vec::new();
    for id in ind.first_ids() {
        parts.push(
            first_releases(http, sources, id, VINTAGE_WINDOW)
                .await
                .with_context(|| format!("{id} (first releases)"))?,
        );
    }
    let rows = from_parts(ind, &parts)?;
    anyhow::ensure!(!rows.is_empty(), "{}: no first releases", ind.key());
    let rows: BTreeMap<String, Decimal> = rows.into_iter().collect();
    write_rows(&first_path(data_dir, ind), &rows)?;
    Ok(rows.len())
}

/// Downloads each of `keys` that has nothing cached, so a backtest asking
/// for a series never fetched works without a separate `fetch-macro`. A
/// series already cached is left alone, never refreshed: a backtest stays
/// offline and repeatable once its data is there (refresh with
/// `fetch-macro`). Returns a note per download. Unknown key, or a failed
/// download of a missing series: an error.
pub(crate) async fn fetch_missing(
    sources: &Sources,
    data_dir: &Path,
    keys: &[String],
) -> anyhow::Result<Vec<String>> {
    let mut missing = Vec::new();
    let mut first = Vec::new();
    for key in keys {
        let ind = Indicator::from_key(key).with_context(|| {
            let known: Vec<&str> = Indicator::ALL.iter().map(|i| i.key()).collect();
            format!("unknown indicator {key:?}; one of {}", known.join(", "))
        })?;
        if read_cache(data_dir, ind)?.is_empty() && !missing.contains(&ind) {
            missing.push(ind);
        }
        if sources.fred_key.is_some()
            && !ind.first_ids().is_empty()
            && read_first(data_dir, ind)?.is_empty()
            && !first.contains(&ind)
        {
            first.push(ind);
        }
    }
    if missing.is_empty() && first.is_empty() {
        return Ok(Vec::new());
    }
    let http = client()?;
    let mut notes = Vec::new();
    for ind in first {
        let n = fetch_first(&http, sources, data_dir, ind)
            .await
            .with_context(|| {
                format!(
                    "{}: first releases not cached and their download failed; retry with \
                     `trade-bot fetch-macro`, or unset {FRED_KEY_ENV}",
                    ind.key()
                )
            })?;
        notes.push(format!(
            "note: {}: downloaded {n} first releases from FRED's API (later runs reuse them)",
            ind.key()
        ));
    }
    for ind in missing {
        let u = fetch(&http, sources, data_dir, ind)
            .await
            .with_context(|| {
                format!(
                    "{} not cached and its download failed; retry with `trade-bot fetch-macro`",
                    ind.key()
                )
            })?;
        notes.push(format!(
            "note: {}: not cached; downloaded {} values from {} (later runs reuse them; \
             refresh with `trade-bot fetch-macro`)",
            ind.key(),
            u.total,
            ind.source()
        ));
    }
    Ok(notes)
}

/// Every indicator, each on its own: one failing source leaves the others
/// updated.
pub(crate) async fn fetch_all(
    sources: &Sources,
    data_dir: &Path,
) -> Vec<(Indicator, anyhow::Result<Update>)> {
    let http = match client() {
        Ok(h) => h,
        Err(e) => {
            let msg = format!("{e:#}");
            return Indicator::ALL
                .iter()
                .map(|i| (*i, Err(anyhow::anyhow!(msg.clone()))))
                .collect();
        }
    };
    let mut out = Vec::new();
    for ind in Indicator::ALL {
        out.push((ind, fetch(&http, sources, data_dir, ind).await));
    }
    out
}

/// One indicator as the page shows it. Values are decimal strings; the
/// page compares them with its thresholds for colour only.
#[derive(Serialize, Debug)]
pub(crate) struct Reading {
    pub(crate) key: &'static str,
    pub(crate) name: &'static str,
    pub(crate) unit: &'static str,
    pub(crate) source: &'static str,
    /// [`Indicator::about`]: the tooltip.
    pub(crate) about: &'static str,
    /// Day of the newest value (the day it describes, not publication).
    pub(crate) date: Option<String>,
    /// The newest value of the shown measure.
    pub(crate) value: Option<String>,
    /// Extra context (S&P: the close and the average).
    pub(crate) detail: Option<String>,
    /// The measure over the newest [`HISTORY_POINTS`] days, oldest first.
    pub(crate) history: Vec<(String, String)>,
    /// When the cache file was last written (ms since epoch).
    pub(crate) fetched_at: Option<i64>,
    /// Why the cache couldn't be read, or the last refresh failed.
    pub(crate) error: Option<String>,
}

/// Each indicator's reading from the cache (no network).
pub(crate) fn readings(data_dir: &Path) -> Vec<Reading> {
    Indicator::ALL
        .iter()
        .map(|ind| reading(data_dir, *ind))
        .collect()
}

fn reading(data_dir: &Path, ind: Indicator) -> Reading {
    let mut r = Reading {
        key: ind.key(),
        name: ind.name(),
        unit: ind.unit(),
        source: ind.source(),
        about: ind.about(),
        date: None,
        value: None,
        detail: None,
        history: Vec::new(),
        fetched_at: std::fs::metadata(cache_path(data_dir, ind))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_millis()).ok()),
        error: None,
    };
    let rows = match read_cache(data_dir, ind) {
        Ok(rows) => rows,
        Err(e) => {
            r.error = Some(format!("{e:#}"));
            return r;
        }
    };
    let rows: Vec<(String, Decimal)> = rows.into_iter().collect();
    let series: Vec<(String, Decimal)> = match ind {
        _ if ind.vs_average() => {
            let s = vs_average(&rows, SMA_DAYS, HISTORY_POINTS);
            if let (Some((_, close)), Some(avg)) = (rows.last(), average(&rows, SMA_DAYS)) {
                r.detail = Some(format!(
                    "close {}, {SMA_DAYS}-day average {}",
                    close,
                    avg.round_dp(2)
                ));
            } else if !rows.is_empty() {
                r.detail = Some(format!(
                    "{} days cached; the average needs {SMA_DAYS}",
                    rows.len()
                ));
            }
            s
        }
        Indicator::Vix3m => {
            let vix = read_cache(data_dir, Indicator::Vix).unwrap_or_default();
            let s = vix_term(&vix, &rows, HISTORY_POINTS);
            match (s.last(), rows.last()) {
                (Some((d, _)), Some(_)) => {
                    let three = rows.iter().rev().find(|(day, _)| day == d).map(|(_, v)| *v);
                    if let (Some(one), Some(three)) = (vix.get(d), three) {
                        r.detail = Some(format!("VIX {one}, VIX3M {three}"));
                    }
                }
                (None, Some(_)) => {
                    r.detail = Some("refresh VIX too: the ratio needs both".into());
                }
                _ => {}
            }
            s
        }
        // Dollar amounts to one decimal on the page (the cache stays exact).
        Indicator::Stablecoins | Indicator::NetLiquidity => rows
            [rows.len().saturating_sub(HISTORY_POINTS)..]
            .iter()
            .map(|(d, v)| (d.clone(), v.round_dp(1)))
            .collect(),
        _ => rows[rows.len().saturating_sub(HISTORY_POINTS)..].to_vec(),
    };
    if let Some((d, v)) = series.last() {
        r.date = Some(d.clone());
        r.value = Some(v.to_string());
    }
    r.history = series
        .into_iter()
        .map(|(d, v)| (d, v.to_string()))
        .collect();
    r
}

/// VIX / VIX3M to 3 dp on the days both have, the newest `points`.
fn vix_term(
    vix: &BTreeMap<String, Decimal>,
    vix3m: &[(String, Decimal)],
    points: usize,
) -> Vec<(String, Decimal)> {
    let both: Vec<(String, Decimal)> = vix3m
        .iter()
        .filter(|(_, three)| !three.is_zero())
        .filter_map(|(d, three)| {
            vix.get(d)
                .map(|one| (d.clone(), (*one / *three).round_dp(3)))
        })
        .collect();
    both[both.len().saturating_sub(points)..].to_vec()
}

/// Mean of the newest `n` values; `None` with fewer.
fn average(rows: &[(String, Decimal)], n: usize) -> Option<Decimal> {
    if n == 0 || rows.len() < n {
        return None;
    }
    let sum: Decimal = rows[rows.len() - n..].iter().map(|(_, v)| *v).sum();
    Some(sum / Decimal::from(n))
}

/// (close / mean of the `n` closes ending that day − 1) · 100, to 2 dp,
/// for the newest `points` days that have `n` closes behind them.
/// Rolling sum, exact decimals.
fn vs_average(rows: &[(String, Decimal)], n: usize, points: usize) -> Vec<(String, Decimal)> {
    if n == 0 || rows.len() < n {
        return Vec::new();
    }
    let first = (n - 1).max(rows.len().saturating_sub(points));
    let mut sum: Decimal = rows[first + 1 - n..=first].iter().map(|(_, v)| *v).sum();
    let mut out = Vec::with_capacity(rows.len() - first);
    for i in first..rows.len() {
        if i > first {
            sum += rows[i].1 - rows[i - n].1;
        }
        let avg = sum / Decimal::from(n);
        if avg.is_zero() {
            continue;
        }
        let pct = ((rows[i].1 / avg - Decimal::ONE) * Decimal::ONE_HUNDRED).round_dp(2);
        out.push((rows[i].0.clone(), pct));
    }
    out
}

/// The cached series `key`, a rate in percent, as the report's risk-free
/// rate (`backtest --risk-free`). Nothing cached: an error.
pub(crate) fn risk_free(data_dir: &Path, key: &str) -> anyhow::Result<backtest::RiskFree> {
    let ind = Indicator::from_key(key).with_context(|| format!("unknown series {key:?}"))?;
    anyhow::ensure!(
        ind.unit() == "%",
        "{key} is not a rate in percent: pick one of fed_funds, tbill_3m, ust_2y, ust_10y"
    );
    let daily = read_cache(data_dir, ind)?
        .into_iter()
        .map(|(d, v)| Ok((crate::date::parse(&d)?, v)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    anyhow::ensure!(
        !daily.is_empty(),
        "{key}: nothing cached (trade-bot fetch-macro)"
    );
    Ok(backtest::RiskFree {
        name: key.to_owned(),
        daily,
    })
}

/// When the value of `ind` for `day` (UTC midnight) counts as known, by
/// its source's release (module docs), 00:00 UTC. The one rule for
/// backtest replay ([`events`]) and live delivery (`crate::macro_live`).
pub(crate) fn known_at(ind: Indicator, day: bot_core::Timestamp) -> bot_core::Timestamp {
    let d = day.as_millis().div_euclid(DAY_MS);
    // Monday = 0 (1970-01-01 was a Thursday).
    let weekday = |d: i64| (d + 3).rem_euclid(7);
    let known = match ind.release() {
        Release::DaysAfter(n) => d + n,
        Release::NextBusinessDay => {
            let mut next = d + 1;
            while weekday(next) >= 5 {
                next += 1;
            }
            next + 2
        }
        Release::WeeklyMonday => d + (7 - weekday(d)) + 2,
    };
    let launch = ind
        .launched()
        .and_then(|l| crate::date::parse(l).ok())
        .map_or(i64::MIN, |l| l.as_millis().div_euclid(DAY_MS) + 1);
    bot_core::Timestamp::from_millis(known.max(launch) * DAY_MS)
}

/// The cached series named by `keys` as `MarketEvent::Indicator`s for a
/// backtest ending before `to`: raw values (an index level, not its
/// distance from an average: the strategy computes what it needs), each
/// known at [`known_at`] (module docs), those known
/// before `to` only. Earlier ones are all delivered: the context keeps
/// the newest `history_len`, so the first decisions see a full history.
/// Plus a note per series (the assumed delay; a stand-in; a series ending
/// well before `to`). Unknown key or nothing cached: an error.
pub(crate) fn events(
    data_dir: &Path,
    keys: &[String],
    to: bot_core::Timestamp,
) -> anyhow::Result<(Vec<bot_core::MarketEvent>, Vec<String>)> {
    let mut out = Vec::new();
    let mut notes = Vec::new();
    for key in keys {
        let ind = Indicator::from_key(key).with_context(|| {
            let known: Vec<&str> = Indicator::ALL.iter().map(|i| i.key()).collect();
            format!("unknown indicator {key:?}; one of {}", known.join(", "))
        })?;
        let first = read_first(data_dir, ind)?;
        let as_first = !first.is_empty();
        let rows = if as_first {
            first
        } else {
            read_cache(data_dir, ind)?
        };
        if rows.is_empty() {
            bail!(
                "no {key} cached at {}; run `trade-bot fetch-macro` first",
                cache_path(data_dir, ind).display()
            );
        }
        let series = bot_core::SeriesId::new(key.as_str())?;
        let mut last_day = None;
        let mut n = 0;
        let mut held = 0;
        for (d, value) in rows {
            let day = crate::date::parse(&d)?;
            let known_at = known_at(ind, day);
            if ind
                .launched()
                .is_some_and(|l| d.as_str() < l && known_at < to)
            {
                held += 1;
            }
            if known_at >= to {
                break;
            }
            out.push(bot_core::MarketEvent::Indicator(
                bot_core::IndicatorValue::new(bot_core::IndicatorSpec {
                    series: series.clone(),
                    day,
                    value,
                    known_at,
                })?,
            ));
            last_day = Some(day);
            n += 1;
        }
        notes.push(format!(
            "note: {key}: {n} values replayed, each taken as known {}, 00:00 UTC \
             (an assumed publication delay)",
            ind.release_text()
        ));
        if let (Some(l), true) = (ind.launched(), held > 0) {
            notes.push(format!(
                "warning: {key}: the source first published it on {l}; its {held} values \
                 dated before were computed later, with hindsight, so they count as known \
                 only from the day after (a backtest before {l} sees none)"
            ));
        }
        if as_first {
            notes.push(format!(
                "note: {key}: values as first published (FRED API), not today's revisions"
            ));
        } else if let Some(how) = ind.revised() {
            let fix = if ind.first_ids().is_empty() {
                String::new()
            } else {
                format!("; set {FRED_KEY_ENV} to replay first releases")
            };
            notes.push(format!(
                "warning: {key}: {how}; the cache holds today's values, so the backtest \
                 reads revisions made after each decision (first releases aren't kept){fix}"
            ));
        }
        if matches!(ind, Indicator::Nasdaq | Indicator::Baa10y) {
            notes.push(format!(
                "note: {key} stands in for {}: a different series, same direction in stress",
                if ind == Indicator::Nasdaq {
                    "the S&P 500"
                } else {
                    "the high-yield spread"
                }
            ));
        }
        match last_day {
            Some(d) if to.as_millis() - d.as_millis() > STALE_AFTER_DAYS * DAY_MS => {
                notes.push(format!(
                    "warning: {key}: newest value replayed describes {}; later bars see it \
                     unchanged (fetch-macro again, or the source's history ends there)",
                    crate::date::format(d)
                ));
            }
            None => notes.push(format!(
                "warning: {key}: no value known before --to; the strategy never sees one"
            )),
            _ => {}
        }
    }
    out.sort_by_key(bot_core::MarketEvent::ts);
    Ok((out, notes))
}

/// `trade-bot fetch-macro`.
#[derive(clap::Args)]
pub(crate) struct FetchMacroArgs {
    /// Cache root; indicators go under `<data-dir>/macro/`.
    #[arg(long, default_value = "data")]
    data_dir: PathBuf,
}

/// Downloads every indicator; prints one line each with the value the
/// console shows; fails if any failed (after trying them all).
pub(crate) async fn fetch_command(a: FetchMacroArgs) -> anyhow::Result<()> {
    let mut failed = 0;
    let sources = Sources::default();
    let fetched = fetch_all(&sources, &a.data_dir).await;
    let shown = readings(&a.data_dir);
    for ((ind, res), r) in fetched.into_iter().zip(shown) {
        match res {
            Ok(u) => {
                let value = match (&r.value, &r.date) {
                    (Some(v), Some(d)) => format!("{v} {} on {d}", r.unit),
                    _ => "no value yet".into(),
                };
                let detail = r.detail.map(|d| format!(" [{d}]")).unwrap_or_default();
                println!(
                    "{}: {value}{detail} ({} rows cached, {} new or revised)",
                    r.name, u.total, u.changed
                );
            }
            Err(e) => {
                failed += 1;
                eprintln!("{}: {e:#}", ind.key());
            }
        }
    }
    let revisable = Indicator::ALL.iter().filter(|i| !i.first_ids().is_empty());
    if sources.fred_key.is_some() {
        let http = client()?;
        for ind in revisable {
            if first_fresh(&a.data_dir, *ind, std::time::SystemTime::now()) {
                println!("{}: first releases fetched within a day; kept", ind.key());
                continue;
            }
            match fetch_first(&http, &sources, &a.data_dir, *ind).await {
                Ok(n) => println!("{}: {n} first releases (FRED API)", ind.key()),
                Err(e) => {
                    failed += 1;
                    eprintln!("{} first releases: {e:#}", ind.key());
                }
            }
        }
    } else {
        println!(
            "note: {FRED_KEY_ENV} not set: revised series ({}) cached as revised today only",
            revisable.map(|i| i.key()).collect::<Vec<_>>().join(", ")
        );
    }
    if failed > 0 {
        bail!("{failed} downloads failed");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    /// The run dashboard (api crate) explains each series in its own copy
    /// of the text, since it shows raw levels; it must know every one.
    #[test]
    fn dashboard_explains_every_indicator() {
        let page = include_str!("../../api/src/dashboard.html");
        for ind in super::Indicator::ALL {
            assert!(
                page.contains(&format!("  {}: \"", ind.key())),
                "dashboard.html IND_ABOUT lacks {}",
                ind.key()
            );
            assert!(!ind.about().is_empty());
        }
    }

    use super::*;
    use rust_decimal_macros::dec;

    pub(crate) fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("macro-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The first and newest rows of the real file (2026-12-06).
    pub(crate) const CBOE: &str = "DATE,OPEN,HIGH,LOW,CLOSE\n\
        01/02/1990,17.240000,17.240000,17.240000,17.240000\n\
        12/04/2026,21.490000,22.420000,18.980000,21.670000\n";

    pub(crate) const FRED_HY: &str =
        "observation_date,BAMLH0A0HYM2\n2023-12-05,3.80\n2023-12-06,.\n2026-12-03,3.48\n";

    #[test]
    fn cboe_keeps_the_close_as_an_exact_decimal() {
        assert_eq!(
            parse_cboe(CBOE).unwrap(),
            vec![
                ("1990-01-02".into(), dec!(17.24)),
                ("2026-12-04".into(), dec!(21.67))
            ]
        );
        assert!(parse_cboe("Date,Close\n").is_err());
        assert!(parse_cboe("DATE,OPEN,HIGH,LOW,CLOSE\n13/01/2026,1,1,1,1\n").is_err());
        assert!(parse_cboe("DATE,OPEN,HIGH,LOW,CLOSE\n01/02/2026,1,1,1,x\n").is_err());
    }

    /// A holiday (`.`) is no observation, not zero; another series' file
    /// is refused by its header.
    #[test]
    fn fred_skips_holidays_and_checks_the_series() {
        assert_eq!(
            parse_fred(FRED_HY, "BAMLH0A0HYM2").unwrap(),
            vec![
                ("2023-12-05".into(), dec!(3.8)),
                ("2026-12-03".into(), dec!(3.48))
            ]
        );
        assert!(parse_fred(FRED_HY, "SP500").is_err());
        assert!(parse_fred("DATE,SP500\n2026-02-30,1\n", "SP500").is_err());
    }

    /// The download wins on a shared date (revision); a row only the cache
    /// has (rolled out of FRED's window) stays; nothing new = no write.
    #[test]
    fn merge_keeps_old_rows_and_takes_revisions() {
        let d = temp("merge");
        let rows = |r: &[(&str, Decimal)]| r.iter().map(|(a, b)| ((*a).to_owned(), *b)).collect();
        let u = merge(
            &d,
            Indicator::HyOas,
            rows(&[("2023-12-05", dec!(3.8)), ("2023-12-07", dec!(3.7))]),
        )
        .unwrap();
        assert_eq!((u.changed, u.total), (2, 2));
        let u = merge(
            &d,
            Indicator::HyOas,
            rows(&[("2023-12-07", dec!(3.71)), ("2023-12-08", dec!(3.6))]),
        )
        .unwrap();
        assert_eq!(
            u,
            Update {
                changed: 2,
                total: 3,
                latest: Some(("2023-12-08".into(), dec!(3.6)))
            }
        );
        let cache = read_cache(&d, Indicator::HyOas).unwrap();
        assert_eq!(cache["2023-12-05"], dec!(3.8));
        assert_eq!(cache["2023-12-07"], dec!(3.71));
        let same = merge(&d, Indicator::HyOas, rows(&[("2023-12-08", dec!(3.6))])).unwrap();
        assert_eq!(same.changed, 0);
    }

    #[test]
    fn a_corrupt_cache_is_an_error_not_a_gap() {
        let d = temp("corrupt");
        let p = cache_path(&d, Indicator::Vix);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "date,value\n2026-01-02,1.5\n2026-01-03,oops\n").unwrap();
        assert!(read_cache(&d, Indicator::Vix).is_err());
        assert!(readings(&d)[0].error.is_some());
        assert!(read_cache(&d, Indicator::Sp500).unwrap().is_empty());
    }

    /// Closes 1..=200: mean 100.5; the last close 200 is 200 / 100.5 − 1 =
    /// 99.004975…% above it → 99.00. With 201 closes (2..=201 in the last
    /// window): mean 101.5, 201 / 101.5 − 1 = 98.03% (98.0295…). Fewer than
    /// 200 closes: nothing.
    #[test]
    fn sp500_is_shown_against_its_200_day_average() {
        let rows: Vec<(String, Decimal)> = (1..=201)
            .map(|i| (format!("d{i:03}"), Decimal::from(i)))
            .collect();
        assert_eq!(
            vs_average(&rows[..200], 200, 260),
            vec![("d200".into(), dec!(99.00))]
        );
        assert_eq!(
            vs_average(&rows, 200, 260),
            vec![("d200".into(), dec!(99.00)), ("d201".into(), dec!(98.03))]
        );
        assert_eq!(
            vs_average(&rows, 200, 1),
            vec![("d201".into(), dec!(98.03))]
        );
        assert!(vs_average(&rows[..199], 200, 260).is_empty());
        assert_eq!(average(&rows[..200], 200), Some(dec!(100.5)));
    }

    #[test]
    fn readings_show_the_newest_value_and_a_year_of_history() {
        let d = temp("readings");
        merge(&d, Indicator::Vix, parse_cboe(CBOE).unwrap()).unwrap();
        let r = readings(&d);
        assert_eq!(r[0].key, "vix");
        assert_eq!(
            (r[0].date.as_deref(), r[0].value.as_deref()),
            (Some("2026-12-04"), Some("21.67"))
        );
        assert_eq!(r[0].history.len(), 2);
        assert!(r[0].fetched_at.is_some());
        // Nothing cached: empty, no error.
        assert!(r[1].value.is_none() && r[1].error.is_none() && r[1].fetched_at.is_none());
    }

    /// Series built later with hindsight: `STLFSI4` first published
    /// 2022-11-10, so its 2008-10-17 value (rule: + 7 d) is known only at
    /// 2022-11-11; the dollar index's 2010-01-04 at 2019-02-05 (the day
    /// after its launch), its 2026-12-07 by the weekly rule as before. A replay before
    /// the launch sees nothing and warns; both warn that the source
    /// revises; VIX neither.
    #[test]
    fn values_dated_before_a_series_existed_wait_for_its_launch() {
        let ts = |s: &str| crate::date::parse(s).unwrap();
        assert_eq!(
            known_at(Indicator::Stlfsi, ts("2008-10-17")),
            ts("2022-11-11")
        );
        assert_eq!(
            known_at(Indicator::UsdBroad, ts("2010-01-04")),
            ts("2019-02-05")
        );
        assert_eq!(
            known_at(Indicator::UsdBroad, ts("2026-12-07")),
            ts("2026-12-16")
        );

        let d = temp("events-launch");
        merge(
            &d,
            Indicator::Stlfsi,
            vec![
                ("2008-10-17".into(), dec!(5.1)),
                ("2023-01-06".into(), dec!(-0.2)),
            ],
        )
        .unwrap();
        merge(&d, Indicator::Vix, vec![("2008-10-17".into(), dec!(70))]).unwrap();
        let (none, notes) = events(&d, &["stlfsi".into()], ts("2020-01-01")).unwrap();
        assert!(none.is_empty(), "nothing known before the launch");
        assert!(
            notes
                .iter()
                .any(|n| n.contains("no value known before --to"))
        );
        let (both, notes) = events(&d, &["stlfsi".into()], ts("2024-01-01")).unwrap();
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].ts(), ts("2022-11-11"));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("first published it on 2022-11-10; its 1 values"))
        );
        assert!(notes.iter().any(|n| n.contains("re-estimated every week")));
        let (_, vix) = events(&d, &["vix".into()], ts("2024-01-01")).unwrap();
        assert!(
            !vix.iter()
                .any(|n| n.contains("first published") || n.contains("cache holds"))
        );
    }

    /// The weekly stress index: FRED posted the value of Friday 2026-12-04
    /// on Wednesday 12-09 11:42 CST (17:42 UTC); in a holiday week it goes
    /// up Thursday. Known at Friday 12-11 00:00 UTC: after both. Replayed
    /// before `to` = 12-11 00:00: absent (the old 2-day rule gave 12-06).
    #[test]
    fn the_weekly_stress_index_is_known_a_week_after_its_friday() {
        let ts = |s: &str| crate::date::parse(s).unwrap();
        let posted = ts("2026-12-09").as_millis() + (17 * 60 + 42) * 60_000;
        let holiday_posting = ts("2026-12-10").as_millis() + 15 * 3_600_000;
        let known = known_at(Indicator::Stlfsi, ts("2026-12-04"));
        assert_eq!(known, ts("2026-12-11"));
        assert!(known.as_millis() > posted && known.as_millis() > holiday_posting);
        assert_eq!(known_at(Indicator::Vix, ts("2026-12-04")), ts("2026-12-06"));

        let d = temp("events-stlfsi");
        merge(
            &d,
            Indicator::Stlfsi,
            vec![("2026-12-04".into(), dec!(-0.4519))],
        )
        .unwrap();
        let (before, _) = events(&d, &["stlfsi".into()], ts("2026-12-11")).unwrap();
        assert!(before.is_empty());
        let (after, notes) = events(&d, &["stlfsi".into()], ts("2026-12-12")).unwrap();
        assert_eq!(after.len(), 1);
        assert!(notes[0].contains("known 7 days after"), "{notes:?}");
    }

    /// Fed releases, from FRED on Monday 2026-12-14: `DGS10` ended at
    /// Thursday 12-10 (Friday's value comes Monday afternoon), the weekly
    /// dollar index at Friday 12-04 (posted Monday 12-07). Each value is
    /// known only after its posting, also when a Monday holiday delays it
    /// a day.
    /// The API's shape (2026-12-15), newest first: sorted oldest first,
    /// stamped by UTC day.
    #[test]
    fn fear_and_greed_is_read_by_utc_day() {
        let body = r#"{"name":"Fear and Greed Index","data":[
            {"value":"5","value_classification":"Extreme Fear","timestamp":"1797292800","time_until_update":"65648"},
            {"value":"30","value_classification":"Fear","timestamp":"1517443200"}],
            "metadata":{"error":null}}"#;
        assert_eq!(
            parse_fng(body).unwrap(),
            vec![
                ("2018-02-01".to_string(), dec!(30)),
                ("2026-12-15".to_string(), dec!(5)),
            ]
        );
        let err = r#"{"data":[],"metadata":{"error":"limit"}}"#;
        assert!(parse_fng(err).unwrap_err().to_string().contains("limit"));
    }

    /// USD-pegged total in billions, exact from the JSON text: the real
    /// first row (110,105 → 0.000110105) and a fractional one
    /// (280,817,311,680.59 → 280.81731168059); other pegs ignored.
    #[test]
    fn stablecoin_supply_is_exact_and_in_billions() {
        let body = r#"[{"date":"1511913600","totalCirculating":{"peggedUSD":109970},"totalCirculatingUSD":{"peggedUSD":110105}},
            {"date":"1797292800","totalCirculatingUSD":{"peggedUSD":280817311680.59,"peggedEUR":1.5e8}}]"#;
        assert_eq!(
            parse_stablecoins(body).unwrap(),
            vec![
                ("2017-11-29".to_string(), dec!(0.000110105)),
                ("2026-12-15".to_string(), dec!(280.81731168059)),
            ]
        );
        assert!(parse_stablecoins(r#"[{"date":"1","totalCirculatingUSD":{}}]"#).is_err());
    }

    /// 2026-12-09 from FRED's files that day: WALCL 6,743,107 and WTREGEN
    /// 867,519 (millions), RRP 0.329 on 12-08 (billions, no Wednesday
    /// value: the newest before) → 6,743.107 − 867.519 − 0.329 =
    /// 5,875.259. A Wednesday without a Treasury value, or before any
    /// repo value, is skipped.
    #[test]
    fn net_liquidity_combines_the_three_parts_in_billions() {
        let rows = |r: &[(&str, Decimal)]| -> Vec<(String, Decimal)> {
            r.iter().map(|(d, v)| ((*d).to_string(), *v)).collect()
        };
        let walcl = rows(&[
            ("2002-12-18", dec!(719542)),
            ("2026-12-02", dec!(6737773)),
            ("2026-12-09", dec!(6743107)),
        ]);
        let tga = rows(&[("2002-12-18", dec!(5959)), ("2026-12-09", dec!(867519))]);
        let rrp = rows(&[("2003-02-07", dec!(2.5)), ("2026-12-08", dec!(0.329))]);
        assert_eq!(
            net_liquidity(&walcl, &tga, &rrp).unwrap(),
            vec![("2026-12-09".to_string(), dec!(5875.259))]
        );
        assert!(net_liquidity(&walcl[..1], &tga, &rrp).is_err());
    }

    /// The term structure is VIX / VIX3M on the days both have, to 3 dp:
    /// 2026-12-14 VIX 21.67 over VIX3M 25.06 = 0.86472… → 0.865.
    #[test]
    fn vix_term_is_the_ratio_on_shared_days() {
        let vix = BTreeMap::from([
            ("2026-12-11".to_string(), dec!(30)),
            ("2026-12-14".to_string(), dec!(21.67)),
        ]);
        let three = vec![
            ("2026-12-10".to_string(), dec!(20)),
            ("2026-12-11".to_string(), dec!(24)),
            ("2026-12-14".to_string(), dec!(25.06)),
        ];
        assert_eq!(
            vix_term(&vix, &three, 260),
            vec![
                ("2026-12-11".to_string(), dec!(1.25)),
                ("2026-12-14".to_string(), dec!(0.865)),
            ]
        );
    }

    /// Fear & Greed stamped D (published just after D 00:00 UTC) is known
    /// D + 1; net liquidity for Wednesday D (H.4.1 Thursday afternoon, or
    /// Friday) on Saturday D + 3; VIX3M and stablecoins D + 2.
    #[test]
    fn the_new_series_are_known_after_their_release() {
        let at = |ind, d: &str| {
            crate::date::format(known_at(ind, crate::date::parse(d).unwrap()))[..10].to_owned()
        };
        assert_eq!(at(Indicator::CryptoFng, "2026-12-15"), "2026-12-16");
        assert_eq!(at(Indicator::NetLiquidity, "2026-12-09"), "2026-12-12");
        assert_eq!(at(Indicator::Vix3m, "2026-12-14"), "2026-12-16");
        assert_eq!(at(Indicator::Stablecoins, "2026-12-14"), "2026-12-16");
    }

    #[test]
    fn fed_rates_are_known_after_their_release() {
        let ts = |s: &str| crate::date::parse(s).unwrap();
        let h = 3_600_000;
        // H.15: Thursday → Sunday (posted Fri ~21:15 UTC); Friday and the
        // weekend → Wednesday (posted Mon; Tue in a Monday-holiday week).
        assert_eq!(
            known_at(Indicator::Ust10y, ts("2026-12-10")),
            ts("2026-12-13")
        );
        for d in ["2026-12-11", "2026-12-12", "2026-12-13"] {
            assert_eq!(
                known_at(Indicator::FedFunds, ts(d)),
                ts("2026-12-16"),
                "{d}"
            );
        }
        let holiday_monday_posting = ts("2026-12-15").as_millis() + 22 * h;
        assert!(
            known_at(Indicator::Tbill3m, ts("2026-12-11")).as_millis() > holiday_monday_posting
        );
        // H.10: the week Mon 11-30 .. Fri 12-04 posted Mon 12-07 → Wed 12-09.
        for d in ["2026-11-30", "2026-12-01", "2026-12-04"] {
            assert_eq!(
                known_at(Indicator::UsdBroad, ts(d)),
                ts("2026-12-09"),
                "{d}"
            );
        }
        assert_eq!(
            known_at(Indicator::UsdBroad, ts("2026-12-07")),
            ts("2026-12-16")
        );
        assert_eq!(
            Indicator::from_key("curve_10y2y"),
            Some(Indicator::Curve10y2y)
        );
        assert_eq!(
            Indicator::UsdBroad.urls(&Sources::default()),
            ["https://fred.stlouisfed.org/graph/fredgraph.csv?id=DTWEXBGS"]
        );
    }

    /// VIX days 2026-12-01..03 → known 12-03, 12-04, 12-05 00:00 UTC;
    /// `to` = 12-05 keeps the first two. A wrong key or an empty cache is
    /// an error; a series ending long before `to` is warned about.
    #[test]
    fn backtest_events_are_known_two_days_after_their_day() {
        let d = temp("events");
        let rows = |r: &[(&str, Decimal)]| r.iter().map(|(a, b)| ((*a).to_owned(), *b)).collect();
        merge(
            &d,
            Indicator::Vix,
            rows(&[
                ("2026-12-01", dec!(20)),
                ("2026-12-02", dec!(21)),
                ("2026-12-03", dec!(22)),
            ]),
        )
        .unwrap();
        let ts = |s: &str| crate::date::parse(s).unwrap();
        let (ev, notes) = events(&d, &["vix".into()], ts("2026-12-05")).unwrap();
        let got: Vec<_> = ev
            .iter()
            .map(|e| match e {
                bot_core::MarketEvent::Indicator(v) => (v.day, v.known_at, v.value),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (ts("2026-12-01"), ts("2026-12-03"), dec!(20)),
                (ts("2026-12-02"), ts("2026-12-04"), dec!(21)),
            ]
        );
        assert!(notes[0].contains("2 values replayed"), "{notes:?}");
        assert_eq!(notes.len(), 1);
        let (_, late) = events(&d, &["vix".into()], ts("2027-01-01")).unwrap();
        assert!(late.iter().any(|n| n.contains("2026-12-03")), "{late:?}");
        assert!(events(&d, &["VIX".into()], ts("2027-01-01")).is_err());
        assert!(events(&d, &["sp500".into()], ts("2027-01-01")).is_err());
    }

    /// The fetch against a local stand-in for Cboe and FRED: VIX and the
    /// spread land in the cache; a source answering 404 fails alone.
    /// A key only in FRED's form; never printed.
    #[test]
    fn a_fred_key_is_checked_and_hidden() {
        let k = FredKey::parse(" abcdefghijklmnopqrstuvwxyz123456\n").unwrap();
        assert_eq!(format!("{k:?}"), "FredKey(hidden)");
        assert!(FredKey::parse("ABCDEFGHIJKLMNOPQRSTUVWXYZ123456").is_none());
        assert!(FredKey::parse("abc&series_id=x").is_none());
        assert!(FredKey::parse("").is_none());
    }

    /// A first-release file written now is fresh for a day; one written 25
    /// hours ago, or none, isn't.
    #[test]
    fn first_releases_are_kept_for_a_day() {
        let d = temp("first-fresh");
        let now = std::time::SystemTime::now();
        assert!(!first_fresh(&d, Indicator::Stlfsi, now), "no file");
        let rows: BTreeMap<String, Decimal> = [("2023-01-06".to_owned(), dec!(-0.21))].into();
        write_rows(&first_path(&d, Indicator::Stlfsi), &rows).unwrap();
        assert!(first_fresh(&d, Indicator::Stlfsi, now));
        assert!(first_fresh(
            &d,
            Indicator::Stlfsi,
            now + Duration::from_secs(23 * 3600)
        ));
        assert!(!first_fresh(
            &d,
            Indicator::Stlfsi,
            now + Duration::from_secs(25 * 3600)
        ));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// WTREGEN as FRED served it (2026-12-20): billions until 2025-11-12,
    /// millions since. Its 2020-07-29 first release 1816.687 (vintage
    /// 2020-07-30, billions) → 1816687 in today's millions; one first
    /// published in millions stays. An index reworded stays as is; a scale
    /// word appearing or a vintage no period covers is refused.
    #[test]
    fn first_releases_are_put_in_todays_units() {
        let p = |a: &str, b: &str, u: &str| (a.to_owned(), b.to_owned(), u.to_owned());
        let tga = [
            p("2008-12-18", "2019-08-20", "Billions of Dollars"),
            p("2020-06-11", "2025-11-12", "Billions of U.S. Dollars"),
            p("2025-11-13", "9999-12-31", "Millions of U.S. Dollars"),
        ];
        let first = |rows: &[(&str, &str, Decimal)]| -> BTreeMap<String, (String, Decimal)> {
            rows.iter()
                .map(|(d, s, v)| ((*d).to_owned(), ((*s).to_owned(), *v)))
                .collect()
        };
        assert_eq!(
            in_todays_units(
                "WTREGEN",
                first(&[
                    ("2020-07-29", "2020-07-30", dec!(1816.687)),
                    ("2026-12-16", "2026-12-17", dec!(850123))
                ]),
                &tga
            )
            .unwrap(),
            vec![
                ("2020-07-29".to_owned(), dec!(1816687)),
                ("2026-12-16".to_owned(), dec!(850123))
            ]
        );
        assert!(
            in_todays_units(
                "WTREGEN",
                first(&[("2020-01-01", "2019-12-01", dec!(1))]),
                &tga
            )
            .is_err(),
            "a gap in the periods"
        );
        let index = [
            p("2019-02-04", "2019-06-23", "Index Jan 2, 2006=100"),
            p("2019-06-24", "9999-12-31", "Index Jan 2006=100"),
        ];
        assert_eq!(
            in_todays_units(
                "DTWEXBGS",
                first(&[("2010-01-04", "2019-02-04", dec!(95.5))]),
                &index
            )
            .unwrap(),
            vec![("2010-01-04".to_owned(), dec!(95.5))]
        );
        let changed = [
            p("2019-02-04", "2019-06-23", "Index"),
            p("2019-06-24", "9999-12-31", "Millions of Dollars"),
        ];
        assert!(
            in_todays_units(
                "X",
                first(&[("2010-01-04", "2019-02-04", dec!(1))]),
                &changed
            )
            .is_err()
        );
    }

    /// A stand-in for FRED's API holding the stress index's real-time
    /// periods (vintages 2023-01-11, -18, -25): 2023-01-06 first -0.21,
    /// revised to -0.25 on -18; 2023-01-13 `.` at first, -0.28 from -25;
    /// 2023-01-20 -0.3. Observations answer like FRED's: periods
    /// overlapping the asked window, starts clipped to it; no window =
    /// today's vintage. Anything without the key: FRED's error.
    async fn fred_api_standin(key: &'static str) -> String {
        use axum::Router;
        use axum::extract::Query;
        use axum::routing::get;
        type Q = Query<std::collections::HashMap<String, String>>;
        const SEGMENTS: [(&str, &str, &str, &str); 5] = [
            ("2023-01-06", "2023-01-11", "2023-01-17", "-0.21"),
            ("2023-01-06", "2023-01-18", "9999-12-31", "-0.25"),
            ("2023-01-13", "2023-01-18", "2023-01-24", "."),
            ("2023-01-13", "2023-01-25", "9999-12-31", "-0.28"),
            ("2023-01-20", "2023-01-25", "9999-12-31", "-0.3"),
        ];
        let refused = r#"{"error_code":400,"error_message":"Bad Request.  The value for variable api_key is not registered."}"#;
        let app = Router::new()
            .route(
                "/fred/series/vintagedates",
                get(move |Query(q): Q| async move {
                    if q.get("api_key").map(String::as_str) != Some(key) {
                        return refused.to_owned();
                    }
                    r#"{"count":3,"vintage_dates":["2023-01-11","2023-01-18","2023-01-25"]}"#
                        .to_owned()
                }),
            )
            .route(
                "/fred/series",
                get(move |Query(q): Q| async move {
                    if q.get("api_key").map(String::as_str) != Some(key) {
                        return refused.to_owned();
                    }
                    r#"{"seriess":[{"id":"STLFSI4","realtime_start":"2023-01-11","realtime_end":"9999-12-31","units":"Index"}]}"#
                        .to_owned()
                }),
            )
            .route(
                "/fred/series/observations",
                get(move |Query(q): Q| async move {
                    if q.get("api_key").map(String::as_str) != Some(key)
                        || q.get("series_id").map(String::as_str) != Some("STLFSI4")
                        || q.get("output_type").map(String::as_str) != Some("1")
                    {
                        return refused.to_owned();
                    }
                    let today = ("9999-12-31".to_owned(), "9999-12-31".to_owned());
                    let (a, b) = match (q.get("realtime_start"), q.get("realtime_end")) {
                        (Some(a), Some(b)) => (a.clone(), b.clone()),
                        _ => today,
                    };
                    let rows: Vec<String> = SEGMENTS
                        .iter()
                        .filter(|(_, rs, re, _)| *rs <= b.as_str() && *re >= a.as_str())
                        .map(|(d, rs, re, v)| {
                            let rs = if *rs < a.as_str() { a.as_str() } else { rs };
                            format!(
                                r#"{{"realtime_start":"{rs}","realtime_end":"{re}","date":"{d}","value":"{v}"}}"#
                            )
                        })
                        .collect();
                    format!(
                        r#"{{"count":{},"offset":0,"limit":100000,"observations":[{}]}}"#,
                        rows.len(),
                        rows.join(",")
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{addr}")
    }

    /// First releases from every vintage: 2023-01-06 → -0.21 (not the
    /// revised -0.25), 2023-01-13 → -0.28 (its `.` was no release),
    /// 2023-01-20 → -0.3; the same asked one vintage at a time (windows)
    /// or all at once. Today's values (the API in place of fredgraph):
    /// -0.25, -0.28, -0.3. A backtest replays the first releases once
    /// fetched, and says so; before, it warns and names the key. A wrong
    /// key: FRED's message, never the key.
    #[tokio::test]
    async fn first_releases_replace_revised_values_in_a_backtest() {
        const KEY: &str = "abcdefghijklmnopqrstuvwxyz123456";
        let mut sources = Sources::at(&fred_api_standin(KEY).await);
        sources.fred_key = FredKey::parse(KEY);
        let http = client().unwrap();
        let want = vec![
            ("2023-01-06".to_owned(), dec!(-0.21)),
            ("2023-01-13".to_owned(), dec!(-0.28)),
            ("2023-01-20".to_owned(), dec!(-0.3)),
        ];
        for window in [1, 2, VINTAGE_WINDOW] {
            assert_eq!(
                first_releases(&http, &sources, "STLFSI4", window)
                    .await
                    .unwrap(),
                want,
                "window {window}"
            );
        }
        let d = temp("first");
        let u = fetch(&http, &sources, &d, Indicator::Stlfsi).await.unwrap();
        assert_eq!(u.latest, Some(("2023-01-20".into(), dec!(-0.3))));
        assert_eq!(
            read_cache(&d, Indicator::Stlfsi).unwrap()["2023-01-06"],
            dec!(-0.25)
        );

        let to = crate::date::parse("2023-02-01").unwrap();
        let value = |e: &bot_core::MarketEvent| match e {
            bot_core::MarketEvent::Indicator(v) => v.value,
            _ => panic!("not an indicator"),
        };
        let (today, notes) = events(&d, &["stlfsi".into()], to).unwrap();
        assert_eq!(today.iter().map(value).collect::<Vec<_>>()[0], dec!(-0.25));
        assert!(
            notes.iter().any(|n| n.contains("set FRED_API_KEY")),
            "{notes:?}"
        );
        let notes = fetch_missing(&sources, &d, &["stlfsi".into()])
            .await
            .unwrap();
        assert!(
            notes
                .iter()
                .any(|n| n.contains("downloaded 3 first releases")),
            "{notes:?}"
        );
        let (first, notes) = events(&d, &["stlfsi".into()], to).unwrap();
        assert_eq!(
            first.iter().map(value).collect::<Vec<_>>(),
            vec![dec!(-0.21), dec!(-0.28), dec!(-0.3)]
        );
        assert!(
            notes.iter().any(|n| n.contains("as first published")),
            "{notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.contains("re-estimated")),
            "{notes:?}"
        );

        let other = "zyxwvutsrqponmlkjihgfedcba654321";
        sources.fred_key = FredKey::parse(other);
        let e = fetch_first(&http, &sources, &d, Indicator::Stlfsi)
            .await
            .unwrap_err();
        let e = format!("{e:#}");
        assert!(e.contains("not registered") && !e.contains(other), "{e}");
        sources.fred_key = None;
        let e = fetch_first(&http, &sources, &d, Indicator::Stlfsi)
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("FRED_API_KEY"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn fetch_all_updates_each_source_on_its_own() {
        use axum::Router;
        use axum::extract::Query;
        use axum::http::StatusCode;
        use axum::routing::get;
        let app = Router::new()
            .route(
                "/api/global/us_indices/daily_prices/VIX_History.csv",
                get(|| async { CBOE }),
            )
            .route(
                "/graph/fredgraph.csv",
                get(
                    |Query(q): Query<std::collections::HashMap<String, String>>| async move {
                        match q.get("id").map(String::as_str) {
                            Some("BAMLH0A0HYM2") => Ok(FRED_HY),
                            _ => Err(StatusCode::NOT_FOUND),
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let base = format!("http://{addr}");
        let d = temp("fetch");
        let out = fetch_all(&Sources::at(&base), &d).await;
        let keys: Vec<_> = out.iter().map(|(i, r)| (i.key(), r.is_ok())).collect();
        assert_eq!(
            keys,
            vec![
                ("vix", true),
                ("sp500", false),
                ("hy_oas", true),
                ("nasdaq", false),
                ("baa10y", false),
                ("stlfsi", false),
                ("fed_funds", false),
                ("tbill_3m", false),
                ("ust_2y", false),
                ("ust_10y", false),
                ("curve_10y2y", false),
                ("curve_10y3m", false),
                ("real_10y", false),
                ("breakeven_10y", false),
                ("usd_broad", false),
                ("vix3m", false),
                ("crypto_fng", false),
                ("stablecoins", false),
                ("net_liquidity", false),
            ]
        );
        assert_eq!(Indicator::from_key("baa10y"), Some(Indicator::Baa10y));
        assert_eq!(Indicator::from_key("VIX"), None);
        assert_eq!(
            Indicator::Stlfsi.urls(&Sources::default()),
            ["https://fred.stlouisfed.org/graph/fredgraph.csv?id=STLFSI4"]
        );
        assert!(format!("{:#}", out[1].1.as_ref().unwrap_err()).contains("404"));
        assert_eq!(read_cache(&d, Indicator::Vix).unwrap().len(), 2);
        assert_eq!(read_cache(&d, Indicator::HyOas).unwrap().len(), 2);

        // Only what's missing is downloaded: VIX is cached now, so a
        // changed source doesn't touch it; the spread is fetched once.
        let e = temp("missing");
        write_cache(
            &e,
            Indicator::Vix,
            &BTreeMap::from([("2026-01-02".to_string(), dec!(99))]),
        )
        .unwrap();
        let src = Sources::at(&format!("http://{addr}"));
        let keys = |k: &[&str]| k.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let notes = fetch_missing(&src, &e, &keys(&["vix", "hy_oas", "hy_oas"]))
            .await
            .unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("hy_oas: not cached; downloaded 2 values"));
        assert_eq!(
            read_cache(&e, Indicator::Vix).unwrap(),
            BTreeMap::from([("2026-01-02".to_string(), dec!(99))])
        );
        assert!(
            fetch_missing(&src, &e, &keys(&["vix", "hy_oas"]))
                .await
                .unwrap()
                .is_empty()
        );
        let err = fetch_missing(&src, &e, &keys(&["sp500"]))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("sp500 not cached and its download failed"));
        assert!(
            fetch_missing(&src, &e, &keys(&["fear_greed"]))
                .await
                .is_err()
        );
    }
}
