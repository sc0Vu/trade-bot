//! Run configuration: `config/config.toml` (or `--config` / `BOT_CONFIG`),
//! then `BOT_*` environment variables (`BOT_EXCHANGE__NETWORK=demo`),
//! into one typed struct.
//!
//! `deny_unknown_fields` everywhere: a typo is an error, never a silent
//! default, and there is no field a secret could go in, so `api_key = ...`
//! in a file fails to load (invariant 6). Keys come only from
//! `BINANCE_API_KEY` / `BINANCE_API_SECRET`.

use anyhow::{Context, bail};
use bot_core::{Decimal, InstrumentId, Interval, Notional, VenueId};
use exchange::binance::Network;
use exchange::binance::usdm_live::SymbolMargin;
use figment::Figment;
use figment::providers::{Env, Format, Toml};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Default config path, relative to the working directory.
pub const DEFAULT_PATH: &str = "config/config.toml";

/// What the config intends. Live also needs `exchange.network = "live"` and
/// the `--live --i-understand` flags; see [`crate::gate`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Paper,
    Live,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub mode: Mode,
    /// This bot's name (`[a-z0-9_-]`, 1–64), for several bots on one
    /// machine: it goes into the default database file
    /// (`data/<network>[-usdm|-etoro]-<name>.db`) and the kill-switch
    /// marker, so two bots never share books or a tripped switch. Unset:
    /// the names without it (one bot per network and venue family).
    #[serde(default)]
    pub name: Option<String>,
    pub exchange: ExchangeSection,
    /// The only instruments the bot may trade, as written: `venue:SYMBOL`,
    /// or a bare symbol on `exchange.venue` (`crate::symbols`).
    #[serde(rename = "whitelist")]
    whitelist_raw: Vec<String>,
    /// The whitelist as full ids, filled in at load.
    #[serde(skip)]
    pub whitelist: Vec<InstrumentId>,
    pub strategy: StrategySection,
    #[serde(default)]
    pub engine: EngineSection,
    /// Exposure limits (`engine::EngineConfig::max_exposure`). Default
    /// none.
    #[serde(default)]
    pub limits: LimitsSection,
    #[serde(default)]
    pub db: DbSection,
    #[serde(default)]
    pub metrics: MetricsSection,
    #[serde(default)]
    pub api: ApiSection,
    #[serde(default)]
    pub log: LogSection,
    /// Keep a share of the quote cash in Binance Simple Earn (live only).
    #[serde(default)]
    pub earn: EarnSection,
    /// How a paper run on a venue without a testnet (MAX) fills orders.
    /// Required with `exchange.venue = "max"`; unused on Binance, whose
    /// paper runs trade on its testnet or demo network.
    pub paper: Option<PaperSection>,
    /// Margin terms of a perpetual paper run (`exchange.venue =
    /// "binance-usdm"`, required there).
    pub perp: Option<PerpSection>,
    /// eToro account declarations (`exchange.venue = "etoro"` only).
    pub etoro: Option<EtoroSection>,
    /// Alpaca run settings (`exchange.venue = "alpaca"` only; optional).
    pub alpaca: Option<AlpacaSection>,
    /// Market-wide series (VIX, the S&P 500, ...) the strategy receives
    /// (`ctx.indicator`). Default none: the run fetches nothing.
    #[serde(default)]
    pub indicators: IndicatorsSection,
    /// SEC 8-K filings of whitelisted US stocks (`crate::filings`): the
    /// engine refuses opening orders after a bankruptcy or listing notice.
    /// Default none.
    #[serde(default)]
    pub filings: FilingsSection,
    /// Quote stablecoins watched for a broken USD peg (`crate::depeg`):
    /// the engine refuses opening orders priced in one while it is off.
    /// Default none.
    #[serde(default)]
    pub depeg: DepegSection,
}

/// One whitelist instrument named by `key`: a full id, or a bare symbol
/// found on exactly one venue of the whitelist.
pub(crate) fn whitelisted(
    key: &str,
    whitelist: &[InstrumentId],
    what: &str,
) -> anyhow::Result<InstrumentId> {
    let matches: Vec<&InstrumentId> = whitelist
        .iter()
        .filter(|i| {
            if key.contains(':') {
                i.to_string().eq_ignore_ascii_case(key)
            } else {
                i.symbol().as_str().eq_ignore_ascii_case(key)
            }
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!("{what}: {key:?} is not in the whitelist"),
        _ => bail!("{what}: {key:?} is on more than one venue here; write the full id"),
    }
}

/// `[filings]`: whose SEC 8-Ks a run watches (`crate::filings`) and what
/// the engine does about them (`engine::FilingGate`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilingsSection {
    /// Whitelisted US stocks (bare symbol or full id) whose 8-Ks are
    /// watched; empty = off. Needs env `SEC_USER_AGENT` to download
    /// (without it the cache alone, one warning).
    #[serde(default)]
    pub symbols: Vec<String>,
    /// Minutes between downloads (default 5, 1 to 10: a filing counts as
    /// known 15 minutes after acceptance, in backtests too).
    #[serde(default = "five")]
    pub poll_minutes: u64,
    /// Cache root (filings under `<data_dir>/filings/sec/`). Default `data`.
    #[serde(default = "data_dir")]
    pub data_dir: std::path::PathBuf,
    /// Refuse opening orders after an item 3.01 (listing notice) too
    /// (default false: a voluntary move between exchanges is filed under it
    /// as well, e.g. Walmart to Nasdaq 2025-11-20).
    #[serde(default)]
    pub listing_notice: bool,
    /// Close the position at market after an item 1.03 (bankruptcy), as the
    /// delisting exit does (default false: only new buys refused).
    #[serde(default)]
    pub exit_on_bankruptcy: bool,
    /// Days the gate holds after the filing became known (default 365).
    #[serde(default = "a_year")]
    pub window_days: u64,
}

fn five() -> u64 {
    5
}

fn a_year() -> u64 {
    365
}

impl Default for FilingsSection {
    fn default() -> Self {
        Self {
            symbols: Vec::new(),
            poll_minutes: five(),
            data_dir: data_dir(),
            listing_notice: false,
            exit_on_bankruptcy: false,
            window_days: a_year(),
        }
    }
}

impl FilingsSection {
    /// The watched instruments, checked against `whitelist`, and the poll.
    pub(crate) fn checked(&self, whitelist: &[InstrumentId]) -> anyhow::Result<Vec<InstrumentId>> {
        if !(1..=crate::filings::MAX_POLL_MINUTES).contains(&self.poll_minutes) {
            bail!(
                "filings.poll_minutes must be 1 to {} (a filing counts as known 15 minutes after acceptance)",
                crate::filings::MAX_POLL_MINUTES
            );
        }
        if self.window_days == 0 {
            bail!("filings.window_days must be >= 1");
        }
        let mut out = Vec::new();
        for key in &self.symbols {
            let id = whitelisted(key, whitelist, "filings.symbols")?;
            if out.contains(&id) {
                bail!("filings.symbols lists {id} twice");
            }
            out.push(id);
        }
        Ok(out)
    }

    /// The engine's response.
    pub(crate) fn gate(&self) -> engine::FilingGate {
        engine::FilingGate {
            bankruptcy: true,
            listing_notice: self.listing_notice,
            exit_on_bankruptcy: self.exit_on_bankruptcy,
            window: std::time::Duration::from_secs(self.window_days.saturating_mul(86_400)),
        }
    }
}

/// `[depeg]`: which quote stablecoins a run watches (`crate::depeg`) and
/// what the engine does while one is off its peg (`engine::DepegGate`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepegSection {
    /// Coins watched (`USDT`, `USDC`); empty = off.
    #[serde(default)]
    pub assets: Vec<String>,
    /// Largest distance from $1 still counted as pegged (default `"0.02"`).
    #[serde(default = "two_percent", deserialize_with = "exact_decimal")]
    pub threshold: Decimal,
    /// Consecutive hourly closes needed to change state (default 2).
    #[serde(default = "two")]
    pub bars: usize,
    /// Minutes between downloads (default 5, 1 to 8: a bar counts as known
    /// 10 minutes after its close, in backtests too).
    #[serde(default = "five")]
    pub poll_minutes: u64,
    /// Cache root (bars under `<data_dir>/depeg/`). Default `data`.
    #[serde(default = "data_dir")]
    pub data_dir: std::path::PathBuf,
    /// Close positions quoted in a depegged coin at market (default
    /// false). A spot sell is paid in that coin: this cuts price exposure,
    /// it doesn't get out of the coin.
    #[serde(default)]
    pub exit: bool,
    /// With `exit`: a whitelisted stablecoin pair quoted in the run's
    /// quote (`"USDCUSDT"` in a USDT run; bare or full id) the engine buys
    /// with the quote once the other positions are closed
    /// (`engine::DepegGate::exit_to`). Local paper runs only: venue
    /// brokers don't track the account's quote cash. Default none.
    #[serde(default)]
    pub exit_to: Option<String>,
    /// `exit_to` as a whitelist id, set at load.
    #[serde(skip)]
    exit_to_id: Option<InstrumentId>,
}

fn two_percent() -> Decimal {
    Decimal::new(2, 2)
}

fn two() -> usize {
    2
}

impl Default for DepegSection {
    fn default() -> Self {
        Self {
            assets: Vec::new(),
            threshold: two_percent(),
            bars: two(),
            poll_minutes: five(),
            data_dir: data_dir(),
            exit: false,
            exit_to: None,
            exit_to_id: None,
        }
    }
}

impl DepegSection {
    /// The watched coins (each with a USD reference), the rule, checked.
    pub(crate) fn checked(&self) -> anyhow::Result<(Vec<bot_core::Asset>, crate::depeg::Rule)> {
        if !(1..=crate::depeg::MAX_POLL_MINUTES).contains(&self.poll_minutes) {
            bail!(
                "depeg.poll_minutes must be 1 to {} (a bar counts as known 10 minutes after its close)",
                crate::depeg::MAX_POLL_MINUTES
            );
        }
        let rule = crate::depeg::Rule {
            threshold: self.threshold,
            bars: self.bars,
        }
        .checked()?;
        let mut out = Vec::new();
        for a in &self.assets {
            let asset =
                bot_core::Asset::new(a.as_str()).with_context(|| format!("depeg.assets: {a:?}"))?;
            crate::depeg::pair_of(&asset).context("depeg.assets")?;
            if out.contains(&asset) {
                bail!("depeg.assets lists {asset} twice");
            }
            out.push(asset);
        }
        Ok((out, rule))
    }

    /// Resolves `exit_to` against `whitelist`; it needs `exit`.
    pub(crate) fn resolve(&mut self, whitelist: &[InstrumentId]) -> anyhow::Result<()> {
        let Some(key) = &self.exit_to else {
            return Ok(());
        };
        anyhow::ensure!(
            self.exit,
            "depeg.exit_to needs depeg.exit = true (positions are closed before the quote is moved)"
        );
        self.exit_to_id = Some(whitelisted(key, whitelist, "depeg.exit_to")?);
        Ok(())
    }

    /// The engine's response.
    pub(crate) fn gate(&self) -> engine::DepegGate {
        engine::DepegGate {
            refuse: true,
            exit: self.exit,
            exit_to: self.exit_to_id.clone(),
        }
    }
}

/// `[indicators]`: which market-wide series a run fetches and hands the
/// strategy, as a backtest's `--indicators` does (`crate::macro_live`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndicatorsSection {
    /// Series keys (`vix`, `sp500`, `hy_oas`, `nasdaq`, `baa10y`,
    /// `stlfsi`, rates `fed_funds`, `tbill_3m`, `ust_2y`, `ust_10y`,
    /// `curve_10y2y`, `curve_10y3m`, `real_10y`, `breakeven_10y`,
    /// `usd_broad`, `vix3m`, `crypto_fng`, `stablecoins`, `net_liquidity`);
    /// empty = none.
    #[serde(default)]
    pub series: Vec<String>,
    /// Minutes between downloads from Cboe / FRED (default 60, at least
    /// 5: the sources publish once a day).
    #[serde(default = "sixty")]
    pub poll_minutes: u64,
    /// Cache root shared with `fetch-macro` and the console (series under
    /// `<data_dir>/macro/`). Default `data`.
    #[serde(default = "data_dir")]
    pub data_dir: std::path::PathBuf,
}

fn data_dir() -> std::path::PathBuf {
    "data".into()
}

impl Default for IndicatorsSection {
    fn default() -> Self {
        Self {
            series: Vec::new(),
            poll_minutes: sixty(),
            data_dir: data_dir(),
        }
    }
}

impl IndicatorsSection {
    /// The configured series, checked: known keys, none twice, a poll of
    /// at least 5 minutes.
    pub(crate) fn checked(&self) -> anyhow::Result<Vec<crate::macro_data::Indicator>> {
        if self.poll_minutes < 5 {
            bail!("indicators.poll_minutes must be >= 5 (the sources publish daily)");
        }
        let mut out = Vec::new();
        for key in &self.series {
            let ind = crate::macro_data::Indicator::from_key(key).with_context(|| {
                let known: Vec<&str> = crate::macro_data::Indicator::ALL
                    .iter()
                    .map(|i| i.key())
                    .collect();
                format!(
                    "indicators.series: unknown {key:?}; one of {}",
                    known.join(", ")
                )
            })?;
            if out.contains(&ind) {
                bail!("indicators.series lists {key:?} twice");
            }
            out.push(ind);
        }
        Ok(out)
    }
}

/// `[etoro]`: what the account holder declares about the eToro account.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EtoroSection {
    /// A signed US tax form (W-8BEN) is on file with eToro. A real
    /// account needs it to trade instruments eToro flags `requiresW8Ben`
    /// (US stocks); without this the bot refuses them at start rather than
    /// have eToro refuse every order. Default false; demo ignores it.
    #[serde(default)]
    pub w8ben_signed: bool,
    /// Paper trade the whitelist as stock CFDs on live eToro prices: shorts
    /// allowed, 1x, closed out where a position's loss reaches half its
    /// margin, nothing sent to eToro (`[paper]` required, `mode =
    /// "paper"`). The backtest's `--cfd` model on the run's bars.
    #[serde(default)]
    pub cfd: bool,
    /// With `cfd`: `"local"` (default) = the paper run above; `"venue"` =
    /// CFD orders on the eToro account (demo under `--paper`, real money
    /// through the live gate's three locks): a sell from flat opens a 1x
    /// CFD short, longs stay the real asset. See [`CfdFills`].
    #[serde(default)]
    pub cfd_fills: CfdFills,
    /// More stock splits than the list built in (`config/splits/
    /// etoro.toml` format): one announced since this binary was built.
    /// The run books each, and its bars and orders follow it.
    #[serde(default)]
    pub splits_file: Option<std::path::PathBuf>,
    /// Share of a dividend withheld from a long in a CFD paper run (US
    /// tax: 30% without a treaty, the default); shorts pay it gross. In
    /// [0, 1], a string. Same meaning as `backtest --dividend-tax`.
    #[serde(default, deserialize_with = "opt_exact_decimal")]
    pub dividend_tax: Option<rust_decimal::Decimal>,
}

impl EtoroSection {
    /// What a long receives and a short pays of a dividend.
    pub fn dividend_terms(&self) -> anyhow::Result<bot_core::DividendTerms> {
        let tax = self
            .dividend_tax
            .unwrap_or(rust_decimal::Decimal::new(3, 1));
        bot_core::DividendTerms::new(rust_decimal::Decimal::ONE - tax, rust_decimal::Decimal::ONE)
            .map_err(|_| anyhow::anyhow!("etoro.dividend_tax must be in [0, 1]"))
    }
}

/// `[alpaca]`: an Alpaca paper run's settings (all optional).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlpacaSection {
    /// The account the key (`ALPACA_API_KEY_ID` / `ALPACA_API_SECRET_KEY`,
    /// or `exchange.key_env` / `secret_env`) belongs to: `"paper"`
    /// (default) or `"live"`. Its trading host serves the assets
    /// (filters); paper and live accounts have separate keys. Nothing is
    /// ordered either way.
    #[serde(default)]
    pub account: AlpacaAccount,
    /// More stock splits than the list built in (`config/splits/
    /// alpaca.toml` format): one announced since this binary was built.
    #[serde(default)]
    pub splits_file: Option<std::path::PathBuf>,
    /// Share of a dividend withheld from a long (US tax: 30% without a
    /// treaty, the default); shorts pay it gross. In [0, 1], a string. Same
    /// meaning as `backtest --dividend-tax`.
    #[serde(default, deserialize_with = "opt_exact_decimal")]
    pub dividend_tax: Option<rust_decimal::Decimal>,
}

impl AlpacaSection {
    /// What a long receives and a short pays of a dividend.
    pub fn dividend_terms(&self) -> anyhow::Result<bot_core::DividendTerms> {
        let tax = self
            .dividend_tax
            .unwrap_or(rust_decimal::Decimal::new(3, 1));
        bot_core::DividendTerms::new(rust_decimal::Decimal::ONE - tax, rust_decimal::Decimal::ONE)
            .map_err(|_| anyhow::anyhow!("alpaca.dividend_tax must be in [0, 1]"))
    }
}

/// Which Alpaca account a run's key belongs to (`[alpaca] account`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlpacaAccount {
    #[default]
    Paper,
    Live,
}

impl AlpacaAccount {
    /// The exchange crate's account (its trading host).
    pub fn account(self) -> exchange::alpaca::Account {
        match self {
            Self::Paper => exchange::alpaca::Account::Paper,
            Self::Live => exchange::alpaca::Account::Live,
        }
    }
}

/// Where an `[etoro] cfd` run's orders fill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CfdFills {
    /// The local CFD paper broker on live eToro prices: nothing sent.
    #[default]
    Local,
    /// Orders on the eToro account: 1x CFD shorts (market only, closed
    /// out by eToro at half the margin), real longs.
    Venue,
}

/// Where a USDⓈ-M run's orders fill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PerpFills {
    /// The local paper broker on live futures prices (`--paper` only):
    /// nothing is sent to Binance. Needs `[paper]`.
    #[default]
    Local,
    /// Orders on `exchange.network`'s futures exchange: testnet / demo
    /// under `--paper`, real money only through the live gate's three
    /// locks. Books in `data/<network>-usdm.db` by default.
    Venue,
}

/// `[perp]`: how a USDⓈ-M run margins its positions and where it fills.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerpSection {
    /// `"local"` (default) or `"venue"`; see [`PerpFills`].
    #[serde(default)]
    pub fills: PerpFills,
    /// Leverage for every whitelisted symbol (≥ 1; refused above what the
    /// account's brackets allow).
    pub leverage: u32,
    /// `"isolated"` (default) or `"cross"`.
    #[serde(default)]
    pub margin: bot_core::margin::MarginMode,
    /// Which network's futures host the account's margin brackets are read
    /// from (a signed call; `BINANCE_API_KEY` / `BINANCE_API_SECRET` must
    /// belong to it). Default `demo`.
    #[serde(default = "demo")]
    pub brackets_from: Network,
    /// Liquidation clearance fee rate (`"0.0125"`); default the highest
    /// published `liquidationFee` of the symbols.
    #[serde(default, deserialize_with = "opt_exact_decimal")]
    pub clearance: Option<Decimal>,
    /// `[perp.symbols.<SYMBOL>]`: leverage and/or margin mode for one
    /// whitelisted symbol (bare or full id), over the defaults above.
    #[serde(default, rename = "symbols")]
    symbols_raw: BTreeMap<String, PerpSymbolSection>,
    /// `symbols_raw` resolved against the whitelist at load.
    #[serde(skip)]
    overrides: HashMap<InstrumentId, SymbolMargin>,
}

/// `[perp.symbols.<SYMBOL>]`: what differs for that symbol.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PerpSymbolSection {
    leverage: Option<u32>,
    margin: Option<bot_core::margin::MarginMode>,
}

impl PerpSection {
    /// The leverage and margin mode `id` trades at: its
    /// `[perp.symbols]` entry where it has one, else `leverage` / `margin`.
    pub fn margin_for(&self, id: &InstrumentId) -> SymbolMargin {
        self.overrides.get(id).copied().unwrap_or(SymbolMargin {
            leverage: self.leverage,
            mode: self.margin,
        })
    }

    /// Every symbol's terms that differ from the defaults, for
    /// [`UsdmConfig`](exchange::binance::usdm_live::UsdmConfig).
    pub fn overrides(&self) -> &HashMap<InstrumentId, SymbolMargin> {
        &self.overrides
    }

    /// Resolves `[perp.symbols]` keys to whitelisted ids (a bare symbol
    /// takes the whitelist entry it names); an unknown, ambiguous or
    /// repeated symbol, or leverage 0, is an error.
    fn resolve(&mut self, whitelist: &[InstrumentId]) -> anyhow::Result<()> {
        let mut out = HashMap::new();
        for (key, entry) in &self.symbols_raw {
            let matches: Vec<&InstrumentId> = whitelist
                .iter()
                .filter(|i| {
                    if key.contains(':') {
                        i.to_string().eq_ignore_ascii_case(key)
                    } else {
                        i.symbol().as_str().eq_ignore_ascii_case(key)
                    }
                })
                .collect();
            let id = match matches.as_slice() {
                [one] => (*one).clone(),
                [] => bail!("[perp.symbols.{key}]: not in the whitelist"),
                _ => bail!("[perp.symbols.{key}]: on more than one venue here; write the full id"),
            };
            if entry.leverage == Some(0) {
                bail!("[perp.symbols.{key}]: leverage must be >= 1");
            }
            let terms = SymbolMargin {
                leverage: entry.leverage.unwrap_or(self.leverage),
                mode: entry.margin.unwrap_or(self.margin),
            };
            if out.insert(id.clone(), terms).is_some() {
                bail!("[perp.symbols]: {id} is listed twice");
            }
        }
        self.overrides = out;
        Ok(())
    }
}

fn demo() -> Network {
    Network::Demo
}

/// Which exchange the bot trades on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Venue {
    /// Binance spot (`binance:BTCUSDT`): testnet, demo or mainnet.
    #[default]
    Binance,
    /// MAX by MaiCoin (`max:BTCUSDT`, `max:BTCTWD`). No testnet: paper only
    /// (live MAX data, local fills) until live orders are built.
    Max,
    /// Binance USDⓈ-M perpetual futures (`binance-usdm:BTCUSDT`): backtest,
    /// `fetch-data`, and paper runs (live futures prices, local fills and
    /// margin, `[paper]` + `[perp]`). Live orders are refused until margin
    /// is handled against the venue.
    #[serde(rename = "binance-usdm")]
    #[value(name = "binance-usdm")]
    BinanceUsdm,
    /// eToro (`etoro:AAPL`, `etoro:BTC`): the real asset, long only, market
    /// orders. Keys `ETORO_PUBLIC_KEY` / `ETORO_PRIVATE_KEY` (data too).
    /// `run --paper` = the demo account (`exchange.network` testnet or
    /// demo), real money through the live gate's three locks.
    Etoro,
    /// Binance.US (`binance-us:BTCUSD`), the US exchange: Binance's spot
    /// API on its own host, books and accounts. No testnet: backtest,
    /// `fetch-data` and paper runs (live Binance.US bars, local fills);
    /// real orders only through the live gate's three locks.
    #[serde(rename = "binance-us")]
    #[value(name = "binance-us")]
    BinanceUs,
    /// Revolut X (`revolut-x:BTCUSD`), Revolut's crypto exchange: no
    /// sandbox, and even its candles need a key (`REVOLUT_X_API_KEY` +
    /// `REVOLUT_X_PRIVATE_KEY`). `fetch-data` and backtests only; runs are
    /// refused until paper and orders are built.
    #[serde(rename = "revolut-x")]
    #[value(name = "revolut-x")]
    RevolutX,
    /// OKX spot (`okx:BTCUSDT` = OKX's `BTC-USDT`): keyless candles and
    /// filters, so `fetch-data` and backtests need no account. With
    /// `[paper]`: local paper fills on OKX's live candles, no key. Without:
    /// orders on OKX (keys `OKX_API_KEY`, `OKX_API_SECRET`,
    /// `OKX_API_PASSPHRASE`): `run --paper` = demo trading (network testnet
    /// or demo), real money through the live gate's three locks.
    Okx,
    /// Bybit spot (`bybit:BTCUSDT`): keyless candles and filters, so
    /// `fetch-data` and backtests need no account; paper runs on Bybit's
    /// live candles with local fills (`[paper]` required, no key, no 1s).
    /// No order is sent to Bybit: live mode is refused.
    Bybit,
    /// Hyperliquid perpetuals (`hyperliquid:BTC`, quoted in USDC): keyless
    /// candles, funding and margin tables, so `fetch-data` and backtests
    /// need no account or wallet; paper runs on Hyperliquid's live candles
    /// and funding with local fills and margin (`[paper]` + `[perp]`, no
    /// key, no 1s). No order is sent to Hyperliquid: live mode is refused.
    Hyperliquid,
    /// Alpaca, US stocks (`alpaca:AAPL`): bars and assets need a key even
    /// on the free plan (`ALPACA_API_KEY_ID` / `ALPACA_API_SECRET_KEY`).
    /// `fetch-data`, backtests and paper runs (Alpaca's bars, local
    /// fills, `[paper]` required); live mode is refused: no order is sent
    /// to Alpaca. Never run against Alpaca (no key at hand).
    Alpaca,
}

impl Venue {
    /// The venue part of its instrument ids.
    pub fn id(self) -> VenueId {
        let name = match self {
            Self::Binance => "binance",
            Self::Max => exchange::max::VENUE,
            Self::BinanceUsdm => exchange::binance::usdm::VENUE,
            Self::Etoro => exchange::etoro::VENUE,
            Self::BinanceUs => exchange::binance::US_VENUE,
            Self::RevolutX => exchange::revolut_x::VENUE,
            Self::Okx => exchange::okx::VENUE,
            Self::Alpaca => exchange::alpaca::VENUE,
            Self::Bybit => exchange::bybit::VENUE,
            Self::Hyperliquid => exchange::hyperliquid::VENUE,
        };
        VenueId::new(name).unwrap_or_else(|_| unreachable!("valid venue id"))
    }
}

/// The local paper broker's settings (`[paper]`), as in `backtest`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaperSection {
    /// Starting balance in the first whitelisted instrument's quote asset
    /// (`"1000"`).
    pub initial_cash: Notional,
    /// Maker and taker fee as a fraction (`"0.0015"`), charged as the
    /// venue charges it (received asset on spot, quote on futures and
    /// eToro). Omitted: the venue's own fee, read at start where the venue
    /// publishes it (MAX VIP 0 keyless, USDⓈ-M the account's signed
    /// commission per symbol), else its stated rate (Binance.US 0 / 0.02%,
    /// eToro CFD 0.15%); see `PaperFees`.
    #[serde(default, deserialize_with = "opt_exact_decimal")]
    pub fee: Option<Decimal>,
    /// Taker slippage in basis points (`"20"`). Required, like
    /// `backtest --slippage-bps`: a market order never fills at the price
    /// the decision saw.
    #[serde(deserialize_with = "exact_decimal")]
    pub slippage_bps: Decimal,
    /// Slippage in US pre- and after-market hours (4:00–9:30 and
    /// 16:00–20:00 New York), when it differs (`"10"`). Default:
    /// `slippage_bps`.
    #[serde(default, deserialize_with = "opt_exact_decimal")]
    pub slippage_extended_bps: Option<Decimal>,
    /// Slippage at night (20:00–4:00 New York) and on weekends, when it
    /// differs (`"10"`): eToro's 24/5 session. Default: `slippage_bps`.
    #[serde(default, deserialize_with = "opt_exact_decimal")]
    pub slippage_overnight_bps: Option<Decimal>,
    /// Keep the paper books on disk (`data/paper-<venue>[-<name>].db`, or
    /// `db.url`, stamped network `paper`) so a restart resumes cash,
    /// positions, margins, fills and strategy state instead of starting
    /// flat. Default false: books in memory, every run starts flat.
    /// Working orders never survive a restart (as a venue run's reconcile
    /// cancels them). `initial_cash` then only seeds new books: a different
    /// value on existing books is refused (set it back, or start new books
    /// with another `name` / `db.url`); fee and slippage may change (they
    /// apply to fills from then on).
    #[serde(default)]
    pub persist: bool,
}

impl PaperSection {
    /// The broker's slippage model: `slippage_bps`, with the session rates
    /// where set.
    pub fn slippage(&self) -> anyhow::Result<exchange::paper::BpsSlippage> {
        exchange::paper::BpsSlippage::new(self.slippage_bps)
            .and_then(|s| s.with_sessions(self.slippage_extended_bps, self.slippage_overnight_bps))
            .context("paper slippage rates must be >= 0")
    }
}

/// `[earn]`: keep `ratio` of the quote cash in Binance Simple Earn.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EarnSection {
    /// Off unless set.
    #[serde(default)]
    pub enabled: bool,
    /// Share of the quote cash (spot free + Earn) kept in Earn (`"0.1"` =
    /// 10%). In (0, 1). Required when enabled.
    #[serde(default, deserialize_with = "opt_exact_decimal")]
    pub ratio: Option<Decimal>,
    /// Move only when off by more than this share of the cash (`"0.01"`,
    /// the default), so small moves don't churn. In [0, 0.5).
    #[serde(default = "one_percent", deserialize_with = "exact_decimal")]
    pub band: Decimal,
    /// `flexible` (the default; redeemable any time) or `locked` (a
    /// `locked_days` term: only topped up, never redeemed early).
    #[serde(default)]
    pub product: EarnProductKind,
    /// Term of the locked product. Required with `product = "locked"`.
    pub locked_days: Option<u32>,
    /// Minutes between sweeps (default 60).
    #[serde(default = "sixty")]
    pub interval_minutes: u64,
}

/// `[earn] product`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EarnProductKind {
    #[default]
    Flexible,
    Locked,
}

fn one_percent() -> Decimal {
    Decimal::new(1, 2)
}

fn sixty() -> u64 {
    60
}

impl Default for EarnSection {
    fn default() -> Self {
        Self {
            enabled: false,
            ratio: None,
            band: one_percent(),
            product: EarnProductKind::Flexible,
            locked_days: None,
            interval_minutes: sixty(),
        }
    }
}

impl EarnSection {
    /// The sweep settings, if enabled and valid (see `Config::validate`).
    pub fn to_exchange(&self) -> Option<exchange::binance::earn::EarnConfig> {
        if !self.enabled {
            return None;
        }
        Some(exchange::binance::earn::EarnConfig {
            ratio: self.ratio?,
            band: self.band,
            product: match self.product {
                EarnProductKind::Flexible => exchange::binance::earn::EarnProduct::Flexible,
                EarnProductKind::Locked => exchange::binance::earn::EarnProduct::Locked {
                    days: self.locked_days?,
                },
            },
            every: std::time::Duration::from_secs(self.interval_minutes.saturating_mul(60)),
        })
    }
}

fn opt_exact_decimal<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Decimal>, D::Error> {
    exact_decimal(d).map(Some)
}

/// A decimal from a string only (`"0.0015"`), never a TOML float
/// (invariant 1).
fn exact_decimal<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Decimal, D::Error> {
    let s = String::deserialize(d)?;
    Decimal::from_str_exact(&s).map_err(serde::de::Error::custom)
}

/// Logging for `run`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogSection {
    /// A `tracing` filter, the syntax `RUST_LOG` takes (`"info,sqlx=warn"`,
    /// `"info,exchange=debug"`). Unset: `info,sqlx=warn`. `RUST_LOG`, when
    /// set, overrides it.
    pub level: Option<String>,
    /// How the console shows log lines. Default `text`.
    #[serde(default)]
    pub format: LogFormat,
    /// Also append every log line, as JSON, to this file: the one a log
    /// shipper (Grafana Alloy, Vector, the Datadog agent) tails. Unset: no
    /// file. Rotated by size (`max_mb`, `keep`).
    pub file: Option<PathBuf>,
    /// Rotate `file` once it reaches this many MiB: renamed `<file>.1`
    /// (older ones shift up to `.keep`), a new `<file>` started. 0 = never
    /// (rotate externally). Default 100.
    #[serde(default = "default_log_max_mb")]
    pub max_mb: u64,
    /// Rotated files kept (`<file>.1` .. `<file>.<keep>`), ≥ 1; the oldest
    /// is deleted. Default 5.
    #[serde(default = "default_log_keep")]
    pub keep: u32,
}

fn default_log_max_mb() -> u64 {
    100
}

fn default_log_keep() -> u32 {
    5
}

impl Default for LogSection {
    fn default() -> Self {
        Self {
            level: None,
            format: LogFormat::default(),
            file: None,
            max_mb: default_log_max_mb(),
            keep: default_log_keep(),
        }
    }
}

/// Console log format.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Human-readable lines.
    #[default]
    Text,
    /// One JSON object per line, the same shape as `log.file`'s: for a
    /// container or supervisor that collects stdout.
    Json,
}

/// The log filter for `run`: `RUST_LOG` if set and valid, else the
/// configured `log.level`, else `default`.
pub fn log_filter(rust_log: Option<String>, configured: Option<&str>, default: &str) -> String {
    rust_log
        .filter(|f| tracing_subscriber::EnvFilter::try_new(f).is_ok())
        .or_else(|| configured.map(str::to_owned))
        .unwrap_or_else(|| default.to_owned())
}

/// Env var holding the API's bearer token. Not `BOT_*`: that prefix is the
/// config layer, where it would be read as an `api_token` field. Secrets
/// come only from the environment (invariant 6).
pub const API_TOKEN_VAR: &str = "TRADEBOT_API_TOKEN";

/// The read-only HTTP API for `run` (see the `api` crate).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiSection {
    /// Serve the API. Off by default.
    #[serde(default)]
    pub enabled: bool,
    /// Address to serve on. Default `127.0.0.1:9185`. A non-loopback
    /// address also needs `allow_public` and a token in
    /// `TRADEBOT_API_TOKEN`.
    #[serde(default = "api_listen")]
    pub listen: std::net::SocketAddr,
    /// Permit a non-loopback `listen`. Put TLS (a reverse proxy) in front:
    /// the token travels in a header.
    #[serde(default)]
    pub allow_public: bool,
    /// Serve a read-only dashboard page at `/` of `listen` (needs
    /// `enabled`). Off by default.
    #[serde(default)]
    pub dashboard: bool,
}

impl Default for ApiSection {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: api_listen(),
            allow_public: false,
            dashboard: false,
        }
    }
}

fn api_listen() -> std::net::SocketAddr {
    std::net::SocketAddr::from(([127, 0, 0, 1], 9185))
}

/// The token the API must require, from `TRADEBOT_API_TOKEN`'s value
/// (`env`). A blank value counts as unset. Off loopback a token is
/// mandatory: the API shows the account's books.
pub fn api_token(api: &ApiSection, env: Option<String>) -> anyhow::Result<Option<String>> {
    let token = env.filter(|t| !t.trim().is_empty());
    if !api.listen.ip().is_loopback() && token.is_none() {
        bail!(
            "api.listen {} is not loopback; set {API_TOKEN_VAR} so requests need a token",
            api.listen
        );
    }
    Ok(token)
}

/// Prometheus metrics for `run` (see `telemetry`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsSection {
    /// Serve `/metrics`. Off by default.
    #[serde(default)]
    pub enabled: bool,
    /// Address to serve on. Default `127.0.0.1:9184`. The endpoint has no
    /// authentication, so a non-loopback address also needs
    /// `allow_public`.
    #[serde(default = "metrics_listen")]
    pub listen: std::net::SocketAddr,
    /// Also export positions, cost basis and realized P&L. Off by default:
    /// it puts the account's books on an unauthenticated endpoint.
    #[serde(default)]
    pub include_money: bool,
    /// Permit a non-loopback `listen`. Put a firewall or an authenticating
    /// proxy in front if you set it.
    #[serde(default)]
    pub allow_public: bool,
}

impl Default for MetricsSection {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: metrics_listen(),
            include_money: false,
            allow_public: false,
        }
    }
}

fn metrics_listen() -> std::net::SocketAddr {
    std::net::SocketAddr::from(([127, 0, 0, 1], 9184))
}

/// Where a live run keeps its books (orders, fills, holdings).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbSection {
    /// Database URL. Default: one SQLite file per network,
    /// `data/<network>.db`. The database is stamped with its network on
    /// first use, and opening it for another network is refused.
    pub url: Option<String>,
}

/// The name a network goes by in config, file names and the database
/// stamp.
pub fn network_name(network: Network) -> &'static str {
    match network {
        Network::Testnet => "testnet",
        Network::Demo => "demo",
        Network::Live => "live",
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeSection {
    /// `binance` (default) or `max`.
    #[serde(default)]
    pub venue: Venue,
    /// Binance only: `testnet` (default), `demo` or `live`. Keys must
    /// belong to it.
    #[serde(default)]
    pub network: Network,
    pub rest_url: Option<String>,
    pub ws_url: Option<String>,
    #[serde(default = "one_minute")]
    pub interval: Interval,
    /// Longest one Binance REST request may take, in seconds. Default 10.
    #[serde(default = "ten")]
    pub http_timeout_secs: u64,
    /// How long the market-data feed keeps reconnecting before the run
    /// stops, in seconds. Default 600.
    #[serde(default = "six_hundred")]
    pub max_outage_secs: u64,
    /// Watch the user data stream so only orders that changed are polled
    /// (all are still polled every minute). Default true; off, or with
    /// `rest_url` set, every open order is polled every event.
    #[serde(default = "yes")]
    pub user_stream: bool,
    /// The environment variable holding this run's API key (eToro: the
    /// public key). Default `BINANCE_API_KEY` / `ETORO_PUBLIC_KEY`. Name
    /// another to run several accounts (a Binance sub-account has its own
    /// key) from one environment; the value itself never goes in a file.
    pub key_env: Option<String>,
    /// The variable holding the secret (eToro: the private key). Default
    /// `BINANCE_API_SECRET` / `ETORO_PRIVATE_KEY`.
    pub secret_env: Option<String>,
    /// OKX only: the variable holding the key's passphrase (set when the
    /// key was made; OKX signs with it too). Default `OKX_API_PASSPHRASE`.
    pub passphrase_env: Option<String>,
    /// Share of the venue's published request limits this run uses, as a
    /// string (`"0.4"`). Default 0.8. Binance limits per IP and eToro per
    /// key: runs sharing one split it so together they stay under it.
    #[serde(default, deserialize_with = "opt_exact_decimal")]
    pub rate_budget: Option<Decimal>,
    /// Share the venue's request limits with the other bots of the same
    /// scope through the Redis at `[limits] share_url` (required): Binance
    /// request weight per `rate_scope` (one public IP) and host, Binance
    /// orders and eToro per key (hashed). Redis down mid-run → each bot by
    /// its own limits (warned); unreachable at start → refused. Default
    /// false.
    #[serde(default)]
    pub rate_limit_share: bool,
    /// The name bots behind one public IP share (`"vps-1"`, a-z 0-9 . _ -,
    /// up to 64): the IP itself isn't knowable reliably from inside (NAT,
    /// several interfaces). Required with `rate_limit_share`.
    #[serde(default)]
    pub rate_scope: Option<String>,
    /// Venue-side dead-man's switch, in seconds (10–120; 0 = off): the
    /// venue cancels the run's working orders this long after the bot
    /// stops renewing a timer (process killed, network down, engine stuck).
    /// Orders on OKX (default 60, stops never touched) and Binance USDⓈ-M
    /// (default off: Binance's timer cancels stops too); refused anywhere
    /// else. Must cover three requests (≥ 3 × `http_timeout_secs`).
    pub cancel_after_secs: Option<u64>,
}

/// OKX's default cancel-after timeout, in seconds: renewed every 20 s, so
/// two renewals can fail (10 s timeout each by default) before OKX
/// cancels, and a dead bot's orders are gone within a minute.
pub const DEFAULT_CANCEL_AFTER_SECS: u64 = 60;
/// The range both venues take (OKX: 10–120 s; Binance publishes no bounds).
pub const CANCEL_AFTER_SECS: std::ops::RangeInclusive<u64> = 10..=120;

/// Default environment variables of a Binance.US key and secret.
pub const US_KEY_VAR: &str = "BINANCE_US_API_KEY";
/// See [`US_KEY_VAR`].
pub const US_SECRET_VAR: &str = "BINANCE_US_API_SECRET";

impl ExchangeSection {
    /// The two variables a run on this venue reads its keys from (key,
    /// secret); `None` for MAX, which takes no key. A Binance.US paper run
    /// reads none either, but its orders do.
    pub fn key_vars(&self) -> Option<(String, String)> {
        use exchange::binance::signed::{API_KEY_VAR, API_SECRET_VAR};
        use exchange::etoro::client::{API_KEY_VAR as ETORO_KEY, USER_KEY_VAR as ETORO_USER};
        let (key, secret) = match self.venue {
            Venue::Binance | Venue::BinanceUsdm => (API_KEY_VAR, API_SECRET_VAR),
            // Not Binance's: a binance.com key is refused there, and a
            // shared name would invite pasting one for the other.
            Venue::BinanceUs => (US_KEY_VAR, US_SECRET_VAR),
            Venue::RevolutX => (
                exchange::revolut_x::API_KEY_VAR,
                exchange::revolut_x::PRIVATE_KEY_VAR,
            ),
            Venue::Etoro => (ETORO_KEY, ETORO_USER),
            // A paper run reads none; orders do.
            Venue::Okx => (
                exchange::okx::signed::API_KEY_VAR,
                exchange::okx::signed::API_SECRET_VAR,
            ),
            Venue::Alpaca => (
                exchange::alpaca::KEY_ID_VAR,
                exchange::alpaca::SECRET_KEY_VAR,
            ),
            Venue::Max | Venue::Bybit | Venue::Hyperliquid => return None,
        };
        Some((
            self.key_env.clone().unwrap_or_else(|| key.to_owned()),
            self.secret_env.clone().unwrap_or_else(|| secret.to_owned()),
        ))
    }

    /// The variable holding OKX's passphrase (`passphrase_env`, default
    /// `OKX_API_PASSPHRASE`); `None` on every other venue.
    pub fn passphrase_var(&self) -> Option<String> {
        (self.venue == Venue::Okx).then(|| {
            self.passphrase_env
                .clone()
                .unwrap_or_else(|| exchange::okx::signed::PASSPHRASE_VAR.to_owned())
        })
    }

    /// Every variable this venue's orders read their keys from: the
    /// [`key_vars`](Self::key_vars) pair, plus OKX's passphrase.
    pub fn all_key_vars(&self) -> Vec<String> {
        let mut v: Vec<String> = self.key_vars().map(|(k, s)| vec![k, s]).unwrap_or_default();
        v.extend(self.passphrase_var());
        v
    }

    /// OKX's key, secret and passphrase from their variables.
    pub fn okx_credentials(&self) -> anyhow::Result<exchange::okx::signed::OkxCredentials> {
        let (k, s) = self.key_vars().context("this venue takes no key")?;
        let p = self
            .passphrase_var()
            .context("only OKX takes a passphrase")?;
        Ok(exchange::okx::signed::OkxCredentials::from_env_named(
            &k, &s, &p,
        )?)
    }

    /// Binance's API key and secret from [`key_vars`](Self::key_vars).
    pub fn binance_credentials(&self) -> anyhow::Result<exchange::binance::signed::Credentials> {
        let (k, s) = self.key_vars().context("this venue takes no key")?;
        Ok(exchange::binance::signed::Credentials::from_env_named(
            &k, &s,
        )?)
    }

    /// eToro's keys from [`key_vars`](Self::key_vars).
    pub fn etoro_keys(&self) -> anyhow::Result<exchange::etoro::EtoroKeys> {
        let (k, s) = self.key_vars().context("this venue takes no key")?;
        Ok(exchange::etoro::EtoroKeys::from_env_named(&k, &s)?)
    }

    /// Checks the key names and the rate budget.
    fn validate(&self) -> anyhow::Result<()> {
        if self.passphrase_env.is_some() && self.venue != Venue::Okx {
            bail!("exchange.passphrase_env: only OKX keys have a passphrase");
        }
        for (field, name) in [
            ("key_env", &self.key_env),
            ("secret_env", &self.secret_env),
            ("passphrase_env", &self.passphrase_env),
        ] {
            let Some(name) = name else { continue };
            if self.venue == Venue::Max {
                bail!("exchange.{field}: MAX takes no key");
            }
            if self.venue == Venue::Bybit {
                bail!("exchange.{field}: a Bybit run reads no key (no orders on Bybit)");
            }
            if self.venue == Venue::Hyperliquid {
                bail!(
                    "exchange.{field}: a Hyperliquid run reads no key (no orders on Hyperliquid)"
                );
            }
            let ok = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                && !name.starts_with(|c: char| c.is_ascii_digit());
            if !ok {
                bail!("exchange.{field} {name:?}: an environment variable name (A-Z, 0-9, _)");
            }
            if name.starts_with("BOT_") || name == API_TOKEN_VAR {
                bail!(
                    "exchange.{field} {name:?}: BOT_* is the config layer and {API_TOKEN_VAR} \
                     the API's token; name another variable"
                );
            }
        }
        if let Some((k, s)) = self.key_vars()
            && k == s
        {
            bail!("exchange.key_env and secret_env name the same variable {k}");
        }
        if let (Some((k, s)), Some(p)) = (self.key_vars(), self.passphrase_var())
            && (p == k || p == s)
        {
            bail!("exchange.passphrase_env names the same variable {p} as the key or secret");
        }
        if let Some(r) = self.rate_budget
            && (r <= Decimal::ZERO || r > Decimal::ONE)
        {
            bail!("exchange.rate_budget {r} must be in (0, 1]");
        }
        match (&self.rate_scope, self.rate_limit_share) {
            (Some(s), true) => {
                let ok = !s.is_empty()
                    && s.len() <= 64
                    && s.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'.' | b'_' | b'-')
                    });
                if !ok {
                    bail!("exchange.rate_scope {s:?}: 1 to 64 of a-z, 0-9, ., _ and -");
                }
            }
            (None, true) => bail!(
                "exchange.rate_limit_share needs exchange.rate_scope: a name every bot behind \
                 this public IP uses (e.g. \"vps-1\")"
            ),
            (Some(_), false) => bail!("exchange.rate_scope needs exchange.rate_limit_share = true"),
            (None, false) => {}
        }
        if let Some(n) = self.cancel_after_secs {
            if !matches!(self.venue, Venue::Okx | Venue::BinanceUsdm) {
                bail!(
                    "exchange.cancel_after_secs: only orders on OKX and Binance USDⓈ-M have a \
                     venue cancel-after timer"
                );
            }
            if n != 0 {
                self.check_cancel_after(n)?;
            }
        }
        Ok(())
    }

    /// `secs` is in [`CANCEL_AFTER_SECS`] and covers three whole requests,
    /// so one hung renewal can't use up the window.
    pub fn check_cancel_after(&self, secs: u64) -> anyhow::Result<()> {
        if !CANCEL_AFTER_SECS.contains(&secs) {
            bail!("exchange.cancel_after_secs {secs} must be 0 (off) or 10 to 120");
        }
        if secs < 3 * self.http_timeout_secs {
            bail!(
                "exchange.cancel_after_secs {secs} must be at least 3 × http_timeout_secs ({}): \
                 renewals go every third of it and one may take a whole timeout",
                3 * self.http_timeout_secs
            );
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategySection {
    pub name: String,
    /// Strategy-specific; each strategy checks its own params at build.
    #[serde(default)]
    pub params: toml::Table,
}

/// `[limits]`: how much the bot may hold, whatever the strategy decides.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsSection {
    /// The most this bot may hold, in the whitelist's quote (`"5000"`):
    /// Σ |qty · last close| over its own books (perps by notional, either
    /// side) plus what its working orders could add. The engine refuses an
    /// order that would add past it (backtests alike: `--max-exposure`);
    /// sales and reductions always pass. Unset: no budget.
    #[serde(default)]
    pub max_exposure: Option<Notional>,
    /// The most the venue account may hold, whoever placed the trades
    /// (other bots on the same key, the app): before an opening order the
    /// broker reads the account (at most 5 s old) and refuses past it.
    /// Order routes only (a local paper run has no account: refused).
    #[serde(default)]
    pub account_max: Option<Notional>,
    /// A Redis that the bots sharing one venue account reach, on any
    /// machine, for their `account_max` reservations (instead of the
    /// per-machine folder): `rediss://host:port/db` (TLS), or `redis://`
    /// to a loopback host only; no password in the URL. Needs
    /// `account_max` or `[exchange] rate_limit_share` (which keeps the
    /// shared request-rate windows in the same Redis).
    #[serde(default)]
    pub share_url: Option<String>,
    /// The environment variable holding the Redis password (never in a
    /// file); default [`SHARE_PASSWORD_VAR`]. Required unless `share_url`
    /// is loopback.
    #[serde(default)]
    pub share_password_env: Option<String>,
    /// `[limits.groups.<name>]`: budgets over instruments that move
    /// together (`{ symbols = [..], max_exposure = "3000" }`, symbols bare
    /// or full ids, whitelisted), checked by the engine after
    /// `max_exposure` (backtests: `--group`).
    #[serde(default, rename = "groups")]
    groups_raw: BTreeMap<String, GroupSection>,
    /// `groups_raw` resolved against the whitelist at load, in name order.
    #[serde(skip)]
    groups: Vec<engine::ExposureGroup>,
}

/// `[limits.groups.<name>]` as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupSection {
    symbols: Vec<String>,
    max_exposure: Notional,
}

/// One correlated group's budget (`[limits.groups.<name>]`, `backtest
/// --group`): `name` = `[a-z0-9_]{1,32}` (a log field and part of the
/// refusal), `symbols` bare or full ids, each naming exactly one whitelist
/// entry, none twice, at least one; `cap` positive.
pub(crate) fn exposure_group(
    name: &str,
    symbols: &[String],
    cap: Notional,
    whitelist: &[InstrumentId],
) -> anyhow::Result<engine::ExposureGroup> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !ok {
        bail!("group {name:?}: name must be 1 to 32 of a-z, 0-9 and _");
    }
    if symbols.is_empty() {
        bail!("group {name}: list at least one symbol");
    }
    if !cap.is_positive() {
        bail!("group {name}: max_exposure must be positive");
    }
    let mut instruments = Vec::new();
    for s in symbols {
        let id = crate::symbols::listed(s, whitelist).with_context(|| format!("group {name}"))?;
        if instruments.contains(&id) {
            bail!("group {name}: {id} is listed twice");
        }
        instruments.push(id);
    }
    Ok(engine::ExposureGroup {
        name: name.to_owned(),
        instruments,
        max_exposure: cap,
    })
}

/// Default env var of the `[limits] share_url` Redis password.
pub const SHARE_PASSWORD_VAR: &str = "TRADEBOT_SHARE_PASSWORD";

impl LimitsSection {
    /// The correlated groups' budgets, resolved (name order).
    pub fn groups(&self) -> &[engine::ExposureGroup] {
        &self.groups
    }

    /// Resolves `[limits.groups]` against the whitelist
    /// ([`exposure_group`]).
    fn resolve(&mut self, whitelist: &[InstrumentId]) -> anyhow::Result<()> {
        self.groups = self
            .groups_raw
            .iter()
            .map(|(name, g)| {
                exposure_group(name, &g.symbols, g.max_exposure, whitelist)
                    .map_err(|e| anyhow::anyhow!("limits.{e:#}"))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(())
    }

    /// The variable the Redis password is read from, when `share_url` is
    /// set.
    pub fn share_password_var(&self) -> Option<String> {
        self.share_url.as_ref().map(|_| {
            self.share_password_env
                .clone()
                .unwrap_or_else(|| SHARE_PASSWORD_VAR.to_owned())
        })
    }

    /// Whether `share_url` points at this machine (a password optional).
    pub fn share_is_loopback(&self) -> bool {
        self.share_url.as_deref().is_some_and(|u| {
            let rest = u.split_once("://").map_or(u, |(_, r)| r);
            let authority = rest.split(['/', '?']).next().unwrap_or_default();
            let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            let host = match host_port.strip_prefix('[') {
                Some(v6) => v6.split(']').next().unwrap_or_default(),
                None => host_port.split(':').next().unwrap_or_default(),
            };
            exchange::share_redis::is_loopback(host)
        })
    }

    /// Checks `share_url` and its password variable's name; `rate_share` =
    /// `[exchange] rate_limit_share` (a use of `share_url` besides
    /// `account_max`).
    fn validate(&self, rate_share: bool) -> anyhow::Result<()> {
        if rate_share && self.share_url.is_none() {
            bail!(
                "exchange.rate_limit_share keeps the shared limits in the Redis at \
                 limits.share_url: set it"
            );
        }
        if let Some(url) = &self.share_url {
            if self.account_max.is_none() && !rate_share {
                bail!(
                    "limits.share_url shares account_max reservations (and, with \
                     exchange.rate_limit_share, rate limits): set either"
                );
            }
            exchange::share_redis::check_url(url).map_err(|e| anyhow::anyhow!("limits.{e}"))?;
        } else if self.share_password_env.is_some() {
            bail!("limits.share_password_env needs limits.share_url");
        }
        if let Some(name) = &self.share_password_env {
            let ok = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                && !name.starts_with(|c: char| c.is_ascii_digit());
            if !ok {
                bail!(
                    "limits.share_password_env {name:?}: an environment variable name (A-Z, 0-9, _)"
                );
            }
            if name.starts_with("BOT_") || name == API_TOKEN_VAR {
                bail!(
                    "limits.share_password_env {name:?}: BOT_* is the config layer and \
                     {API_TOKEN_VAR} the API's token; name another variable"
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineSection {
    #[serde(default = "five_hundred")]
    pub history_len: usize,
    /// Hours before a scheduled delisting at which the engine itself sells
    /// the holding (and cancels orders on the coin). New buys are refused
    /// from the announcement on. Default 24.
    #[serde(default = "twenty_four")]
    pub delist_exit_hours: u64,
    /// Kill switch: stop the strategy and close everything once the run's
    /// equity (`kill_capital` + its P&L) falls this fraction below its
    /// peak (`"0.25"`). Unset: off. Needs `kill_capital`.
    #[serde(default, deserialize_with = "opt_exact_decimal")]
    pub kill_drawdown: Option<Decimal>,
    /// The capital the kill switch measures from (`"1000"`, in the quote):
    /// what the strategy trades with.
    #[serde(default)]
    pub kill_capital: Option<Notional>,
    /// Daily loss limit (`"50"`, in the quote): once the run's P&L is this
    /// much below where it stood when the UTC day began, orders that would
    /// open or add are refused until the next UTC day. Unset: off.
    #[serde(default)]
    pub daily_loss: Option<Notional>,
    /// With `daily_loss`: also cancel every order and close every position
    /// when it is reached (once per day).
    #[serde(default)]
    pub daily_loss_flatten: bool,
    /// Stale-data guard: refuse orders that would open or add on an
    /// instrument whose newest bar is more than this many of its bars
    /// older than the event decided on (event time, never the clock; no
    /// bar yet = stale). At least 1. Unset: off.
    #[serde(default)]
    pub stale_after_bars: Option<u32>,
}

fn twenty_four() -> u64 {
    24
}

impl EngineSection {
    /// The kill switch, when both fields are set (validated on load).
    pub fn kill_switch(&self) -> Option<engine::KillSwitch> {
        Some(engine::KillSwitch {
            capital: self.kill_capital?,
            max_drawdown: self.kill_drawdown?,
        })
    }

    /// The daily loss limit, when `daily_loss` is set (validated on load).
    pub fn daily_loss(&self) -> Option<engine::DailyLoss> {
        Some(engine::DailyLoss {
            limit: self.daily_loss?,
            flatten: self.daily_loss_flatten,
        })
    }

    /// [`delist_exit_hours`](Self::delist_exit_hours) as a duration.
    pub fn delist_exit(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.delist_exit_hours.saturating_mul(3600))
    }
}

impl Default for EngineSection {
    fn default() -> Self {
        Self {
            history_len: five_hundred(),
            delist_exit_hours: twenty_four(),
            kill_drawdown: None,
            kill_capital: None,
            daily_loss: None,
            daily_loss_flatten: false,
            stale_after_bars: None,
        }
    }
}

fn one_minute() -> Interval {
    Interval::M1
}
fn five_hundred() -> usize {
    500
}
fn yes() -> bool {
    true
}
fn ten() -> u64 {
    10
}
fn six_hundred() -> u64 {
    600
}

impl Config {
    /// Loads `path` (must exist if given explicitly), else `BOT_CONFIG`,
    /// else [`DEFAULT_PATH`], then applies `BOT_*` env overrides, then
    /// validates.
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let explicit = path
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("BOT_CONFIG").map(PathBuf::from));
        let file = match &explicit {
            Some(p) => {
                if !p.exists() {
                    bail!("config file {} not found", p.display());
                }
                Toml::file(p)
            }
            None => Toml::file(DEFAULT_PATH),
        };
        Self::from_figment(Figment::new().merge(file))
    }

    /// `text` as a config file (plus `BOT_*` env, as [`Self::load`]):
    /// for a config not yet on disk (`config init`'s answers).
    pub(crate) fn parse_str(text: &str) -> anyhow::Result<Self> {
        Self::from_figment(Figment::new().merge(Toml::string(text)))
    }

    fn from_figment(f: Figment) -> anyhow::Result<Self> {
        let cfg: Self = f
            .merge(Env::prefixed("BOT_").ignore(&["CONFIG"]).split("__"))
            .extract()
            .context("invalid configuration")?;
        let mut cfg: Self = cfg;
        cfg.whitelist = crate::symbols::qualify(&cfg.whitelist_raw, &cfg.exchange.venue.id())
            .context("whitelist")?;
        crate::symbols::qualify_params(&mut cfg.strategy.params, &cfg.whitelist)
            .context("strategy.params")?;
        if let Some(perp) = cfg.perp.as_mut() {
            perp.resolve(&cfg.whitelist)?;
        }
        cfg.limits.resolve(&cfg.whitelist)?;
        cfg.filings.checked(&cfg.whitelist)?;
        cfg.depeg.checked()?;
        cfg.depeg.resolve(&cfg.whitelist)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> anyhow::Result<()> {
        if let Some(n) = &self.name {
            let ok = !n.is_empty()
                && n.len() <= 64
                && n.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
                });
            if !ok {
                bail!("name {n:?}: 1 to 64 of a-z, 0-9, _ and - (it becomes part of file names)");
            }
        }
        match (self.engine.kill_drawdown, self.engine.kill_capital) {
            (None, None) => {}
            (Some(d), Some(c)) => {
                if d <= Decimal::ZERO || d >= Decimal::ONE {
                    bail!("engine.kill_drawdown must be in (0, 1)");
                }
                if !c.is_positive() {
                    bail!("engine.kill_capital must be positive");
                }
            }
            _ => bail!("engine.kill_drawdown and engine.kill_capital go together"),
        }
        if self.engine.daily_loss.is_some_and(|n| !n.is_positive()) {
            bail!("engine.daily_loss must be positive");
        }
        if self.engine.daily_loss_flatten && self.engine.daily_loss.is_none() {
            bail!("engine.daily_loss_flatten needs engine.daily_loss");
        }
        if self.engine.stale_after_bars == Some(0) {
            bail!("engine.stale_after_bars must be at least 1 (unset = off)");
        }
        if self.limits.max_exposure.is_some_and(|n| !n.is_positive()) {
            bail!("limits.max_exposure must be positive");
        }
        if self.limits.account_max.is_some_and(|n| !n.is_positive()) {
            bail!("limits.account_max must be positive");
        }
        self.limits.validate(self.exchange.rate_limit_share)?;
        if let Some(level) = &self.log.level {
            tracing_subscriber::EnvFilter::try_new(level)
                .with_context(|| format!("log.level {level:?} is not a valid filter"))?;
        }
        if self.log.keep == 0 {
            bail!("log.keep must be >= 1 (rotated files kept)");
        }
        if self.whitelist.is_empty() {
            bail!("whitelist is empty: list the instruments the bot may trade");
        }
        if self.engine.history_len == 0 {
            bail!("engine.history_len must be >= 1");
        }
        self.indicators.checked()?;
        if self.exchange.http_timeout_secs == 0 {
            bail!("exchange.http_timeout_secs must be >= 1");
        }
        if self.api.dashboard && !self.api.enabled {
            bail!("api.dashboard is served by the API: set api.enabled = true too");
        }
        if !self.api.listen.ip().is_loopback() && !self.api.allow_public {
            bail!(
                "api.listen {} is not loopback; set api.allow_public = true to expose it \
                 deliberately (and {API_TOKEN_VAR})",
                self.api.listen
            );
        }
        self.exchange.validate()?;
        let venue = self.exchange.venue.id();
        if let Some(other) = self.whitelist.iter().find(|i| *i.venue() != venue) {
            bail!("whitelist has {other}, but exchange.venue is {venue}");
        }
        if self.etoro.is_some() && self.exchange.venue != Venue::Etoro {
            bail!("[etoro] is for exchange.venue = \"etoro\"");
        }
        if self
            .etoro
            .as_ref()
            .is_some_and(|e| !e.cfd && e.cfd_fills != CfdFills::Local)
        {
            bail!("etoro.cfd_fills needs etoro.cfd = true");
        }
        if self
            .etoro
            .as_ref()
            .is_some_and(|e| e.cfd && e.cfd_fills == CfdFills::Local)
        {
            if self.mode == Mode::Live {
                bail!(
                    "etoro.cfd with cfd_fills = \"local\" is a paper run; \
                     use mode = \"paper\", or cfd_fills = \"venue\" for CFD orders on eToro"
                );
            }
            if self.paper.is_none() {
                bail!(
                    "etoro.cfd needs a [paper] section (initial_cash, slippage_bps; fee optional)"
                );
            }
        }
        if self.exchange.venue == Venue::Etoro {
            if self.exchange.interval == Interval::S1 {
                bail!("eToro serves no 1s candles; set exchange.interval to 1m or longer");
            }
            if self.exchange.rest_url.is_some() || self.exchange.ws_url.is_some() {
                bail!("exchange.rest_url and ws_url are Binance overrides; remove them for eToro");
            }
        }
        if self.exchange.venue == Venue::BinanceUsdm {
            let Some(perp) = &self.perp else {
                bail!(
                    "exchange.venue = \"binance-usdm\" needs a [perp] section (leverage, margin)"
                );
            };
            if perp.fills == PerpFills::Local {
                if self.mode == Mode::Live {
                    bail!(
                        "mode = \"live\" with perp.fills = \"local\": local fills are paper; \
                         set perp.fills = \"venue\" for orders on Binance"
                    );
                }
                if self.paper.is_none() {
                    bail!(
                        "perp.fills = \"local\" needs a [paper] section (initial_cash, slippage_bps; fee optional)"
                    );
                }
            }
            if perp.leverage == 0 {
                bail!("perp.leverage must be >= 1");
            }
            if perp
                .clearance
                .is_some_and(|c| c < Decimal::ZERO || c >= Decimal::ONE)
            {
                bail!("perp.clearance must be in [0, 1)");
            }
            if self.exchange.interval == Interval::S1 {
                bail!("Binance futures serve no 1s klines; set exchange.interval to 1m or longer");
            }
            if self.exchange.rest_url.is_some() || self.exchange.ws_url.is_some() {
                bail!(
                    "exchange.rest_url and ws_url are spot overrides; remove them for binance-usdm"
                );
            }
        } else if self.exchange.venue == Venue::Hyperliquid {
            if self.mode == Mode::Live {
                bail!(
                    "live orders on Hyperliquid are not supported; use mode = \"paper\" \
                     (Hyperliquid prices, local fills and margin)"
                );
            }
            if self.paper.is_none() {
                bail!(
                    "exchange.venue = \"hyperliquid\" needs a [paper] section (initial_cash, slippage_bps; fee optional)"
                );
            }
            let Some(perp) = &self.perp else {
                bail!("exchange.venue = \"hyperliquid\" needs a [perp] section (leverage, margin)");
            };
            if perp.fills != PerpFills::Local {
                bail!("perp.fills = \"venue\": no orders on Hyperliquid; remove it (local fills)");
            }
            if perp.leverage == 0 {
                bail!("perp.leverage must be >= 1");
            }
            if perp
                .clearance
                .is_some_and(|c| c < Decimal::ZERO || c >= Decimal::ONE)
            {
                bail!("perp.clearance must be in [0, 1)");
            }
            if self.exchange.interval == Interval::S1 {
                bail!("Hyperliquid serves no 1s bars; set exchange.interval to 1m or longer");
            }
            if self.exchange.rest_url.is_some() || self.exchange.ws_url.is_some() {
                bail!(
                    "exchange.rest_url and ws_url are Binance overrides; remove them for Hyperliquid"
                );
            }
        } else if self.perp.is_some() {
            bail!("[perp] is for exchange.venue = \"binance-usdm\" or \"hyperliquid\"");
        }
        if self.exchange.venue == Venue::BinanceUs {
            if self.mode == Mode::Paper && self.paper.is_none() {
                bail!(
                    "exchange.venue = \"binance-us\" needs a [paper] section (initial_cash, slippage_bps; fee optional)"
                );
            }
            if self.exchange.interval == Interval::S1 {
                bail!("Binance.US serves no 1s klines; set exchange.interval to 1m or longer");
            }
            if self.exchange.rest_url.is_some() || self.exchange.ws_url.is_some() {
                bail!(
                    "exchange.rest_url and ws_url are Binance overrides; remove them for binance-us"
                );
            }
        }
        if self.exchange.venue == Venue::Okx {
            // [paper] = local fills on OKX's prices; without it, orders on
            // OKX (demo trading on a fake-money network).
            if self.mode == Mode::Live && self.paper.is_some() {
                bail!(
                    "[paper] makes an OKX run local paper fills; remove it for live orders on OKX"
                );
            }
            if self.exchange.rest_url.is_some() || self.exchange.ws_url.is_some() {
                bail!("exchange.rest_url and ws_url are Binance overrides; remove them for OKX");
            }
        }
        if self.exchange.venue == Venue::Bybit {
            if self.mode == Mode::Live {
                bail!(
                    "live orders on Bybit are not supported; use mode = \"paper\" (Bybit \
                     prices, local fills)"
                );
            }
            if self.paper.is_none() {
                bail!(
                    "exchange.venue = \"bybit\" needs a [paper] section (initial_cash, slippage_bps; fee optional)"
                );
            }
            if self.exchange.interval == Interval::S1 {
                bail!("Bybit serves no 1s bars; set exchange.interval to 1m or longer");
            }
            if self.exchange.rest_url.is_some() || self.exchange.ws_url.is_some() {
                bail!("exchange.rest_url and ws_url are Binance overrides; remove them for Bybit");
            }
        }
        if self.alpaca.is_some() && self.exchange.venue != Venue::Alpaca {
            bail!("[alpaca] is for exchange.venue = \"alpaca\"");
        }
        if self.exchange.venue == Venue::Alpaca {
            if self.mode == Mode::Live {
                bail!(
                    "live orders on Alpaca are not supported yet; use mode = \"paper\" (Alpaca \
                     bars, local fills)"
                );
            }
            if self.paper.is_none() {
                bail!(
                    "exchange.venue = \"alpaca\" needs a [paper] section (initial_cash, slippage_bps; fee optional)"
                );
            }
            if self.exchange.interval == Interval::S1 {
                bail!("Alpaca serves no 1s bars; set exchange.interval to 1m or longer");
            }
            if self.exchange.rest_url.is_some() || self.exchange.ws_url.is_some() {
                bail!("exchange.rest_url and ws_url are Binance overrides; remove them for Alpaca");
            }
            if let Some(a) = &self.alpaca {
                a.dividend_terms()?;
            }
        }
        if self.exchange.venue == Venue::Max {
            if self.mode == Mode::Live {
                bail!("live orders on MAX are not supported yet; use mode = \"paper\"");
            }
            if self.paper.is_none() {
                bail!(
                    "exchange.venue = \"max\" needs a [paper] section (initial_cash, slippage_bps; fee optional)"
                );
            }
            if self.exchange.interval == Interval::S1 {
                bail!("MAX serves no 1s klines; set exchange.interval to 1m or longer");
            }
            if self.exchange.rest_url.is_some() || self.exchange.ws_url.is_some() {
                bail!("exchange.rest_url and ws_url are Binance overrides; remove them for MAX");
            }
        }
        if let Some(p) = &self.paper {
            if !p.initial_cash.is_positive() {
                bail!("paper.initial_cash must be positive");
            }
            if p.fee
                .is_some_and(|f| f < Decimal::ZERO || f >= Decimal::ONE)
            {
                bail!("paper.fee must be in [0, 1)");
            }
            if p.slippage_bps < Decimal::ZERO {
                bail!("paper.slippage_bps must be >= 0");
            }
            if [p.slippage_extended_bps, p.slippage_overnight_bps]
                .into_iter()
                .flatten()
                .any(|b| b < Decimal::ZERO)
            {
                bail!("paper.slippage_extended_bps and slippage_overnight_bps must be >= 0");
            }
        }
        if self.earn.enabled {
            let ratio = self
                .earn
                .ratio
                .context("earn.enabled needs earn.ratio (e.g. \"0.1\" for 10%)")?;
            if ratio <= Decimal::ZERO || ratio >= Decimal::ONE {
                bail!("earn.ratio must be in (0, 1)");
            }
            if self.earn.band < Decimal::ZERO || self.earn.band >= Decimal::new(5, 1) {
                bail!("earn.band must be in [0, 0.5)");
            }
            if self.earn.product == EarnProductKind::Locked && self.earn.locked_days.is_none() {
                bail!("earn.product = \"locked\" needs earn.locked_days");
            }
            if self.earn.interval_minutes == 0 {
                bail!("earn.interval_minutes must be >= 1");
            }
            if self.exchange.venue != Venue::Binance {
                bail!("earn (Simple Earn) is Binance only");
            }
            if self.exchange.network != Network::Live {
                bail!(
                    "earn needs exchange.network = \"live\": Binance serves Simple Earn on \
                     its live host only (demo and testnet answer 404)"
                );
            }
        }
        if !self.metrics.listen.ip().is_loopback() && !self.metrics.allow_public {
            bail!(
                "metrics.listen {} is not loopback; the endpoint has no authentication, \
                 so set metrics.allow_public = true to expose it deliberately",
                self.metrics.listen
            );
        }
        Ok(())
    }
}

#[cfg(test)]
// figment's Jail API returns its own large error type; not ours to shrink.
#[allow(clippy::result_large_err)]
mod tests {
    use super::*;
    use figment::Jail;

    const MIN: &str = r#"
        whitelist = ["binance:BTCUSDT"]
        [exchange]
        [strategy]
        name = "buy_and_hold"
        params = { coin = "binance:BTCUSDT", quote_amount = "100", fee = "0.001", slippage_bps = "5" }
    "#;

    fn parse(toml: &str) -> anyhow::Result<Config> {
        Config::from_figment(Figment::new().merge(Toml::string(toml)))
    }

    const MAX_PAPER: &str = r#"
        whitelist = ["max:BTCTWD"]
        [exchange]
        venue = "max"
        [paper]
        initial_cash = "30000"
        fee = "0.0015"
        slippage_bps = "20"
        [strategy]
        name = "dca"
        params = { coin = "max:BTCTWD", quote_amount = "1000", every = "day", fee = "0.0015", slippage_bps = "20" }
    "#;

    const USDM_PAPER: &str = r#"
        whitelist = ["binance-usdm:BTCUSDT"]
        [exchange]
        venue = "binance-usdm"
        interval = "1m"
        [paper]
        initial_cash = "1000"
        fee = "0.0005"
        slippage_bps = "2"
        [perp]
        leverage = 3
        margin = "cross"
        [strategy]
        name = "buy_and_hold"
        params = { coin = "binance-usdm:BTCUSDT", quote_amount = "100", fee = "0.0005", slippage_bps = "2" }
    "#;

    /// `[perp.symbols.X]` overrides X's leverage and/or margin mode (bare
    /// symbol or full id, any case); the rest keep `[perp]`'s. A symbol
    /// outside the whitelist, leverage 0, an unknown key or the same
    /// symbol twice is refused.
    #[test]
    fn perp_terms_can_differ_per_symbol() {
        use bot_core::margin::MarginMode::{Cross, Isolated};
        Jail::expect_with(|_| {
            let two = USDM_PAPER
                .replace("BTCUSDT\"]", "BTCUSDT\", \"ETHUSDT\"]")
                .replace("margin = \"cross\"", "margin = \"isolated\"");
            assert_ne!(two, USDM_PAPER, "fixture lists BTCUSDT");
            let with = |extra: &str| two.replace("[strategy]", &format!("{extra}\n[strategy]"));
            let c = parse(&with(
                "[perp.symbols.ethusdt]\nleverage = 5\nmargin = \"cross\"",
            ))
            .unwrap();
            let p = c.perp.unwrap();
            let btc = "binance-usdm:BTCUSDT".parse().unwrap();
            let eth = "binance-usdm:ETHUSDT".parse().unwrap();
            let m = |l, mode| SymbolMargin { leverage: l, mode };
            assert_eq!(p.margin_for(&btc), m(3, Isolated));
            assert_eq!(p.margin_for(&eth), m(5, Cross));
            assert_eq!(p.overrides().len(), 1);
            let c = parse(&with(
                "[perp.symbols.\"binance-usdm:ETHUSDT\"]\nmargin = \"cross\"",
            ))
            .unwrap();
            assert_eq!(c.perp.unwrap().margin_for(&eth), m(3, Cross));
            for (bad, why) in [
                (
                    "[perp.symbols.SOLUSDT]\nleverage = 2",
                    "not in the whitelist",
                ),
                (
                    "[perp.symbols.ETHUSDT]\nleverage = 0",
                    "leverage must be >= 1",
                ),
                (
                    "[perp.symbols.ETHUSDT]\nleverage = 2\n[perp.symbols.\"binance-usdm:ethusdt\"]\nleverage = 4",
                    "listed twice",
                ),
            ] {
                let err = format!("{:#}", parse(&with(bad)).unwrap_err());
                assert!(err.contains(why), "{bad}: {err}");
            }
            assert!(parse(&with("[perp.symbols.ETHUSDT]\nleverge = 2")).is_err());
            Ok(())
        });
    }

    /// `[perp]` required. Local fills (default) are paper: `[paper]`
    /// required, `mode = "live"` refused. Venue fills need no `[paper]`
    /// and may be live (the run's gate then asks for all three locks).
    /// `[perp]` is refused on another venue.
    #[test]
    fn perpetual_runs_gate_by_where_they_fill() {
        Jail::expect_with(|_| {
            let c = parse(USDM_PAPER).unwrap();
            let p = c.perp.unwrap();
            assert_eq!(p.leverage, 3);
            assert_eq!(p.margin, bot_core::margin::MarginMode::Cross);
            assert_eq!(p.fills, PerpFills::Local);
            assert_eq!((p.brackets_from, p.clearance), (Network::Demo, None));
            let live = format!("mode = \"live\"\n{USDM_PAPER}");
            assert!(
                parse(&live)
                    .unwrap_err()
                    .to_string()
                    .contains("local fills are paper")
            );
            let venue =
                USDM_PAPER.replace("leverage = 3", "leverage = 3\n        fills = \"venue\"");
            let live_venue = format!("mode = \"live\"\n{venue}");
            assert_eq!(
                parse(&live_venue).unwrap().perp.unwrap().fills,
                PerpFills::Venue
            );
            let no_paper = venue.replace(
                "[paper]\n        initial_cash = \"1000\"\n        fee = \"0.0005\"\n        slippage_bps = \"2\"",
                "",
            );
            assert!(parse(&no_paper).unwrap().paper.is_none());
            let no_perp = USDM_PAPER.replace(
                "[perp]\n        leverage = 3\n        margin = \"cross\"",
                "",
            );
            assert!(parse(&no_perp).unwrap_err().to_string().contains("[perp]"));
            let zero = USDM_PAPER.replace("leverage = 3", "leverage = 0");
            assert!(parse(&zero).is_err());
            let spot_with_perp = format!("{MIN}\n[perp]\nleverage = 2");
            assert!(
                parse(&spot_with_perp)
                    .unwrap_err()
                    .to_string()
                    .contains("[perp] is for")
            );
            Ok(())
        });
    }

    /// An eToro demo config loads (the run gate then decides the account);
    /// 1s bars are refused.
    /// Each venue's default key variables (MAX: none), a config's own
    /// names instead, and the names and budgets refused: not a variable
    /// name, the config layer's prefix, the API token, both the same, a
    /// key for MAX, a budget outside (0, 1] or a bare number.
    #[test]
    fn key_variables_and_rate_budget() {
        Jail::expect_with(|_| {
            let vars = |toml: &str| parse(toml).unwrap().exchange.key_vars();
            let pair = |k: &str, s: &str| Some((k.to_owned(), s.to_owned()));
            assert_eq!(vars(MIN), pair("BINANCE_API_KEY", "BINANCE_API_SECRET"));
            assert_eq!(vars(MAX_PAPER), None);
            // Binance.US: its own names, never a binance.com key by default.
            let us = MAX_PAPER
                .replace("max:BTCTWD", "binance-us:BTCUSD")
                .replace("venue = \"max\"", "venue = \"binance-us\"");
            assert_eq!(
                vars(&us),
                pair("BINANCE_US_API_KEY", "BINANCE_US_API_SECRET")
            );
            let etoro = MIN
                .replace("binance:BTCUSDT", "etoro:BTC")
                .replace("[exchange]", "[exchange]\nvenue = \"etoro\"");
            assert_eq!(vars(&etoro), pair("ETORO_PUBLIC_KEY", "ETORO_PRIVATE_KEY"));
            let named = |extra: &str| MIN.replace("[exchange]", &format!("[exchange]\n{extra}"));
            let sub = named(
                "key_env = \"SUB1_KEY\"\nsecret_env = \"SUB1_SECRET\"\nrate_budget = \"0.4\"",
            );
            let c = parse(&sub).unwrap();
            assert_eq!(c.exchange.key_vars(), pair("SUB1_KEY", "SUB1_SECRET"));
            assert_eq!(c.exchange.rate_budget, Some(Decimal::new(4, 1)));
            for bad in [
                "key_env = \"sub1_key\"",
                "key_env = \"1KEY\"",
                "key_env = \"\"",
                "secret_env = \"BOT_SECRET\"",
                "key_env = \"TRADEBOT_API_TOKEN\"",
                "key_env = \"BINANCE_API_SECRET\"",
                "rate_budget = \"0\"",
                "rate_budget = \"1.5\"",
                "rate_budget = 0.4",
            ] {
                assert!(parse(&named(bad)).is_err(), "{bad}");
            }
            let max_key = MAX_PAPER.replace("[exchange]", "[exchange]\nkey_env = \"K\"");
            assert!(parse(&max_key).is_err());
            Ok(())
        });
    }

    fn signed_terms(toml: &str) -> bot_core::DividendTerms {
        parse(toml)
            .unwrap()
            .etoro
            .unwrap()
            .dividend_terms()
            .unwrap()
    }

    #[test]
    fn etoro_config_loads_and_refuses_1s() {
        Jail::expect_with(|_| {
            let toml = r#"
                whitelist = ["etoro:BTC"]
                [exchange]
                venue = "etoro"
                network = "demo"
                interval = "1m"
                [strategy]
                name = "buy_and_hold"
                params = { coin = "etoro:BTC", quote_amount = "20", fee = "0.01", slippage_bps = "5" }
            "#;
            let c = parse(toml).unwrap();
            assert_eq!(c.exchange.venue, Venue::Etoro);
            assert_eq!(Venue::Etoro.id().as_str(), "etoro");
            assert!(parse(&toml.replace("\"1m\"", "\"1s\"")).is_err());
            assert!(!c.etoro.is_some_and(|e| e.w8ben_signed));
            let signed = parse(&format!("{toml}\n[etoro]\nw8ben_signed = true")).unwrap();
            assert!(signed.etoro.unwrap().w8ben_signed);
            assert!(parse(&format!("{MIN}\n[etoro]\nw8ben_signed = true")).is_err());
            // Dividends: 30% withheld from longs unless set; shorts gross.
            let terms = signed_terms(&format!("{toml}\n[etoro]\ndividend_tax = \"0.15\""));
            assert_eq!(
                (terms.long_paid, terms.short_charged),
                (
                    rust_decimal::Decimal::new(85, 2),
                    rust_decimal::Decimal::ONE
                )
            );
            let default = EtoroSection::default().dividend_terms().unwrap();
            assert_eq!(default.long_paid, rust_decimal::Decimal::new(7, 1));
            let bad = parse(&format!("{toml}\n[etoro]\ndividend_tax = \"1.5\"")).unwrap();
            assert!(bad.etoro.unwrap().dividend_terms().is_err());
            assert!(
                parse(&format!("{toml}\n[etoro]\ndividend_tax = 0.15")).is_err(),
                "a float"
            );
            Ok(())
        });
    }

    #[test]
    fn max_paper_loads() {
        Jail::expect_with(|_| {
            let c = parse(MAX_PAPER).unwrap();
            assert_eq!(c.exchange.venue, Venue::Max);
            let p = c.paper.unwrap();
            assert_eq!(p.initial_cash, Notional::new(Decimal::from(30_000)));
            assert_eq!(p.fee, Some(Decimal::new(15, 4)));
            assert_eq!(p.slippage_bps, Decimal::from(20));
            // fee omitted: loads, the venue's own fee is read at start.
            let no_fee = MAX_PAPER.replace("fee = \"0.0015\"\n", "");
            assert_ne!(no_fee, MAX_PAPER);
            assert_eq!(parse(&no_fee).unwrap().paper.unwrap().fee, None);
            let float_fee = MAX_PAPER.replace("fee = \"0.0015\"", "fee = 0.0015");
            assert!(parse(&float_fee).is_err(), "a float");
            assert_eq!(
                (p.slippage_extended_bps, p.slippage_overnight_bps),
                (None, None)
            );
            let night = MAX_PAPER.replace(
                "slippage_bps = \"20\"\n",
                "slippage_bps = \"20\"\nslippage_overnight_bps = \"40\"\n",
            );
            let p = parse(&night).unwrap().paper.unwrap();
            assert_eq!(p.slippage_overnight_bps, Some(Decimal::from(40)));
            p.slippage().unwrap();
            let float = MAX_PAPER.replace(
                "slippage_bps = \"20\"\n",
                "slippage_bps = \"20\"\nslippage_overnight_bps = 40\n",
            );
            assert!(parse(&float).is_err(), "money as a bare number");
            let negative = night.replace("\"40\"", "\"-1\"");
            assert!(parse(&negative).is_err());
            // Binance stays the default venue.
            assert_eq!(parse(MIN).unwrap().exchange.venue, Venue::Binance);
            Ok(())
        });
    }

    #[test]
    fn max_refuses_what_it_cannot_do() {
        Jail::expect_with(|_| {
            let live = MAX_PAPER.replace("whitelist", "mode = \"live\"\nwhitelist");
            assert!(
                parse(&live)
                    .unwrap_err()
                    .to_string()
                    .contains("not supported")
            );
            let no_paper = MAX_PAPER.replace("[paper]", "[unused]");
            assert!(parse(&no_paper).is_err());
            let start = MAX_PAPER.find("[paper]").unwrap();
            let end = MAX_PAPER.find("[strategy]").unwrap();
            let without = format!("{}{}", &MAX_PAPER[..start], &MAX_PAPER[end..]);
            let err = parse(&without).unwrap_err().to_string();
            assert!(err.contains("[paper]"), "{err}");
            let one_sec =
                MAX_PAPER.replace("venue = \"max\"", "venue = \"max\"\ninterval = \"1s\"");
            assert!(parse(&one_sec).is_err());
            let float = MAX_PAPER.replace("slippage_bps = \"20\"\n", "slippage_bps = 20\n");
            assert!(parse(&float).is_err(), "money as a bare number");
            let override_url = MAX_PAPER.replace(
                "venue = \"max\"",
                "venue = \"max\"\nrest_url = \"https://example.com\"",
            );
            assert!(parse(&override_url).is_err());
            Ok(())
        });
    }

    /// Binance.US: a paper run needs `[paper]`; no 1s bars, no URL
    /// overrides; bare symbols take its venue, never binance.com's.
    #[test]
    fn binance_us_refuses_what_it_cannot_do() {
        const US: &str = r#"
            whitelist = ["BTCUSD"]
            [exchange]
            venue = "binance-us"
            [paper]
            initial_cash = "1000"
            fee = "0.0002"
            slippage_bps = "10"
            [strategy]
            name = "buy_and_hold"
            params = { coin = "BTCUSD", quote_amount = "100", fee = "0.0002", slippage_bps = "10" }
        "#;
        Jail::expect_with(|_| {
            let c = parse(US).unwrap();
            assert_eq!(c.whitelist[0].to_string(), "binance-us:BTCUSD");
            let start = US.find("[paper]").unwrap();
            let end = US.find("[strategy]").unwrap();
            let without = format!("{}{}", &US[..start], &US[end..]);
            let err = parse(&without).unwrap_err().to_string();
            assert!(err.contains("[paper]"), "{err}");
            let venue = "venue = \"binance-us\"";
            for extra in ["interval = \"1s\"", "rest_url = \"https://api.binance.us\""] {
                let bad = US.replace(venue, &format!("{venue}\n{extra}"));
                assert!(parse(&bad).is_err(), "{extra}");
            }
            Ok(())
        });
    }

    /// OKX: `[paper]` = local paper (keys unread, live refused); without
    /// it, orders (live allowed, gated at run). Keys default to OKX's own
    /// three names, each renamable; a passphrase name off OKX, or equal to
    /// the key's, is refused.
    #[test]
    fn okx_paper_or_orders() {
        const OKX: &str = r#"
            whitelist = ["BTCUSDT"]
            [exchange]
            venue = "okx"
            [paper]
            initial_cash = "1000"
            fee = "0.001"
            slippage_bps = "5"
            [strategy]
            name = "buy_and_hold"
            params = { coin = "BTCUSDT", quote_amount = "100", fee = "0.001", slippage_bps = "5" }
        "#;
        Jail::expect_with(|_| {
            let c = parse(OKX).unwrap();
            assert_eq!(c.whitelist[0].to_string(), "okx:BTCUSDT");
            assert_eq!(
                c.exchange.all_key_vars(),
                ["OKX_API_KEY", "OKX_API_SECRET", "OKX_API_PASSPHRASE"]
            );
            // OKX serves 1s bars.
            let venue = "venue = \"okx\"";
            let s1 = OKX.replace(venue, &format!("{venue}\ninterval = \"1s\""));
            assert_eq!(parse(&s1).unwrap().exchange.interval, Interval::S1);
            let start = OKX.find("[paper]").unwrap();
            let end = OKX.find("[strategy]").unwrap();
            let orders = format!("{}{}", &OKX[..start], &OKX[end..]);
            assert!(parse(&orders).unwrap().paper.is_none());
            let live = format!("mode = \"live\"\n{OKX}");
            let err = parse(&live).unwrap_err().to_string();
            assert!(err.contains("remove it for live orders"), "{err}");
            let live_orders = format!("mode = \"live\"\n{orders}")
                .replace(venue, &format!("{venue}\nnetwork = \"live\""));
            assert!(parse(&live_orders).is_ok());
            let named = OKX.replace(
                venue,
                &format!(
                    "{venue}\nkey_env = \"OKX_APIKEY\"\nsecret_env = \"OKX_SECRET\"\n\
                     passphrase_env = \"OKX_PASSWORD\""
                ),
            );
            assert_eq!(
                parse(&named).unwrap().exchange.all_key_vars(),
                ["OKX_APIKEY", "OKX_SECRET", "OKX_PASSWORD"]
            );
            for extra in [
                "rest_url = \"https://www.okx.com\"",
                "passphrase_env = \"OKX_API_KEY\"",
                "passphrase_env = \"okx_pass\"",
            ] {
                let bad = OKX.replace(venue, &format!("{venue}\n{extra}"));
                assert!(parse(&bad).is_err(), "{extra}");
            }
            let off_okx = MIN.replace("[exchange]", "[exchange]\npassphrase_env = \"P\"");
            assert!(parse(&off_okx).is_err());
            assert_eq!(parse(MIN).unwrap().exchange.passphrase_var(), None);
            Ok(())
        });
    }

    /// `[filings]` names whitelisted stocks (bare or full id) and becomes
    /// the engine's gate; `[depeg]` names coins with a USD reference.
    /// Off by default; bad entries refused at load.
    #[test]
    fn filings_and_depeg_sections_are_checked_at_load() {
        const BASE: &str = r#"
            whitelist = ["AAPL", "MSFT"]
            [exchange]
            venue = "alpaca"
            interval = "1d"
            [paper]
            initial_cash = "1000"
            slippage_bps = "1"
            [strategy]
            name = "buy_and_hold"
            params = { coin = "AAPL", quote_amount = "100", fee = "0", slippage_bps = "1" }
        "#;
        Jail::expect_with(|_| {
            let c = parse(BASE).unwrap();
            assert!(c.filings.checked(&c.whitelist).unwrap().is_empty());
            assert_eq!(c.filings.gate(), engine::FilingGate::default());
            assert_eq!(c.depeg.gate(), engine::DepegGate::default());
            let on = format!(
                "{BASE}\n[filings]\nsymbols = [\"aapl\", \"alpaca:MSFT\"]\nexit_on_bankruptcy = true\n\
                 listing_notice = false\nwindow_days = 30\n[depeg]\nassets = [\"USDT\"]\n\
                 threshold = \"0.03\"\nbars = 3\nexit = true\n"
            );
            let c = parse(&on).unwrap();
            let ids: Vec<String> = c
                .filings
                .checked(&c.whitelist)
                .unwrap()
                .iter()
                .map(ToString::to_string)
                .collect();
            assert_eq!(ids, ["alpaca:AAPL", "alpaca:MSFT"]);
            assert_eq!(
                c.filings.gate(),
                engine::FilingGate {
                    bankruptcy: true,
                    listing_notice: false,
                    exit_on_bankruptcy: true,
                    window: std::time::Duration::from_secs(30 * 86_400),
                }
            );
            let (assets, rule) = c.depeg.checked().unwrap();
            assert_eq!(assets[0].as_str(), "USDT");
            assert_eq!((rule.threshold, rule.bars), (Decimal::new(3, 2), 3));
            assert!(c.depeg.gate().exit);
            assert_eq!(c.depeg.gate().exit_to, None);
            let to = parse(&format!("{on}exit_to = \"aapl\"\n")).unwrap();
            assert_eq!(
                to.depeg.gate().exit_to,
                Some("alpaca:AAPL".parse().unwrap())
            );
            for bad in [
                "[depeg]\nexit = true\nexit_to = \"TSLA\"",
                "[depeg]\nexit_to = \"AAPL\"",
                "[filings]\nsymbols = [\"TSLA\"]",
                "[filings]\nsymbols = [\"AAPL\", \"aapl\"]",
                "[filings]\npoll_minutes = 11",
                "[filings]\nwindow_days = 0",
                "[depeg]\nassets = [\"FDUSD\"]",
                "[depeg]\nthreshold = 0.02",
                "[depeg]\nbars = 0",
                "[depeg]\npoll_minutes = 9",
            ] {
                assert!(parse(&format!("{BASE}\n{bad}\n")).is_err(), "{bad}");
            }
            Ok(())
        });
    }

    #[test]
    fn alpaca_is_paper_only_with_its_keys() {
        const ALPACA: &str = r#"
            whitelist = ["AAPL"]
            [exchange]
            venue = "alpaca"
            interval = "1d"
            [paper]
            initial_cash = "1000"
            slippage_bps = "1"
            [strategy]
            name = "buy_and_hold"
            params = { coin = "AAPL", quote_amount = "100", fee = "0", slippage_bps = "1" }
        "#;
        Jail::expect_with(|_| {
            let c = parse(ALPACA).unwrap();
            assert_eq!(c.whitelist[0].to_string(), "alpaca:AAPL");
            assert_eq!(
                c.exchange.key_vars(),
                Some((
                    "ALPACA_API_KEY_ID".to_owned(),
                    "ALPACA_API_SECRET_KEY".to_owned()
                ))
            );
            // Defaults: the paper account's key, 30% withheld from longs.
            let a = c.alpaca.clone().unwrap_or_default();
            assert_eq!(a.account, AlpacaAccount::Paper);
            assert_eq!(
                a.dividend_terms().unwrap(),
                bot_core::DividendTerms::new(
                    rust_decimal::Decimal::new(7, 1),
                    rust_decimal::Decimal::ONE
                )
                .unwrap()
            );
            let with = format!("{ALPACA}\n[alpaca]\naccount = \"live\"\ndividend_tax = \"0\"\n");
            let c = parse(&with).unwrap();
            let a = c.alpaca.unwrap();
            assert_eq!(a.account.account(), exchange::alpaca::Account::Live);
            assert_eq!(a.dividend_terms().unwrap(), bot_core::DividendTerms::GROSS);
            let bad_tax = format!("{ALPACA}\n[alpaca]\ndividend_tax = \"1.5\"\n");
            assert!(parse(&bad_tax).is_err());
            let start = ALPACA.find("[paper]").unwrap();
            let end = ALPACA.find("[strategy]").unwrap();
            let without = format!("{}{}", &ALPACA[..start], &ALPACA[end..]);
            let err = parse(&without).unwrap_err().to_string();
            assert!(err.contains("[paper]"), "{err}");
            let live = format!("mode = \"live\"\n{ALPACA}");
            let err = parse(&live).unwrap_err().to_string();
            assert!(err.contains("not supported yet"), "{err}");
            for bad in [
                ALPACA.replace("\"1d\"", "\"1s\""),
                ALPACA.replace("interval = \"1d\"", "rest_url = \"https://x\""),
            ] {
                assert!(parse(&bad).is_err(), "{bad}");
            }
            // [alpaca] on another venue is a mistake.
            let okx = ALPACA
                .replace("venue = \"alpaca\"", "venue = \"okx\"")
                .replace("\"AAPL\"", "\"BTCUSDT\"");
            assert!(parse(&format!("{okx}\n[alpaca]\n")).is_err());
            Ok(())
        });
    }

    /// Bybit: `[paper]` required (fee optional), no key names, no 1s, no
    /// URL overrides, live mode refused.
    #[test]
    fn bybit_is_paper_only() {
        const BYBIT: &str = r#"
            whitelist = ["BTCUSDT"]
            [exchange]
            venue = "bybit"
            [paper]
            initial_cash = "1000"
            slippage_bps = "5"
            [strategy]
            name = "buy_and_hold"
            params = { coin = "BTCUSDT", quote_amount = "100", fee = "0.001", slippage_bps = "5" }
        "#;
        Jail::expect_with(|_| {
            let c = parse(BYBIT).unwrap();
            assert_eq!(c.whitelist[0].to_string(), "bybit:BTCUSDT");
            assert_eq!(c.exchange.key_vars(), None);
            assert!(c.paper.as_ref().unwrap().fee.is_none());
            let start = BYBIT.find("[paper]").unwrap();
            let end = BYBIT.find("[strategy]").unwrap();
            let without = format!("{}{}", &BYBIT[..start], &BYBIT[end..]);
            let err = parse(&without).unwrap_err().to_string();
            assert!(err.contains("[paper]"), "{err}");
            let live = format!("mode = \"live\"\n{BYBIT}");
            let err = parse(&live).unwrap_err().to_string();
            assert!(err.contains("not supported"), "{err}");
            let venue = "venue = \"bybit\"";
            for extra in [
                "interval = \"1s\"",
                "rest_url = \"https://api.bybit.com\"",
                "key_env = \"BYBIT_KEY\"",
            ] {
                let bad = BYBIT.replace(venue, &format!("{venue}\n{extra}"));
                assert!(parse(&bad).is_err(), "{extra}");
            }
            Ok(())
        });
    }

    /// Hyperliquid: `[paper]` and `[perp]` required (local fills only), no
    /// key names, no 1s, no URL overrides, live mode refused.
    #[test]
    fn hyperliquid_is_perp_paper_only() {
        const HL: &str = r#"
            whitelist = ["BTC"]
            [exchange]
            venue = "hyperliquid"
            [paper]
            initial_cash = "1000"
            slippage_bps = "5"
            [perp]
            leverage = 3
            [strategy]
            name = "sma_long_short"
            params = { coin = "BTC", sma_period = 20, band_pct = "0.01", notional = "500", fee = "0.00045", slippage_bps = "5" }
        "#;
        Jail::expect_with(|_| {
            let c = parse(HL).unwrap();
            assert_eq!(c.whitelist[0].to_string(), "hyperliquid:BTC");
            assert_eq!(c.exchange.key_vars(), None);
            assert_eq!(c.perp.as_ref().unwrap().leverage, 3);
            let cut = |from: &str, to: &str| {
                let (a, b) = (HL.find(from).unwrap(), HL.find(to).unwrap());
                format!("{}{}", &HL[..a], &HL[b..])
            };
            let err = parse(&cut("[paper]", "[perp]")).unwrap_err().to_string();
            assert!(err.contains("[paper]"), "{err}");
            let err = parse(&cut("[perp]", "[strategy]")).unwrap_err().to_string();
            assert!(err.contains("[perp]"), "{err}");
            let live = format!("mode = \"live\"\n{HL}");
            let err = parse(&live).unwrap_err().to_string();
            assert!(err.contains("not supported"), "{err}");
            let venue_fills = HL.replace("leverage = 3", "leverage = 3\nfills = \"venue\"");
            let err = parse(&venue_fills).unwrap_err().to_string();
            assert!(err.contains("no orders on Hyperliquid"), "{err}");
            let venue = "venue = \"hyperliquid\"";
            for extra in [
                "interval = \"1s\"",
                "rest_url = \"https://api.hyperliquid.xyz\"",
                "key_env = \"HL_KEY\"",
            ] {
                let bad = HL.replace(venue, &format!("{venue}\n{extra}"));
                assert!(parse(&bad).is_err(), "{extra}");
            }
            Ok(())
        });
    }

    #[test]
    fn whitelist_must_be_on_the_venue() {
        Jail::expect_with(|_| {
            let mixed =
                MAX_PAPER.replace(r#"["max:BTCTWD"]"#, r#"["max:BTCTWD", "binance:BTCUSDT"]"#);
            let err = parse(&mixed).unwrap_err().to_string();
            assert!(err.contains("binance:BTCUSDT"), "{err}");
            let on_binance = MIN.replace(r#"["binance:BTCUSDT"]"#, r#"["max:BTCUSDT"]"#);
            assert!(parse(&on_binance).is_err());
            Ok(())
        });
    }

    #[test]
    fn defaults_are_safe() {
        Jail::expect_with(|_| {
            let c = parse(MIN).unwrap();
            assert_eq!(c.mode, Mode::Paper);
            assert_eq!(c.exchange.network, Network::Testnet);
            assert_eq!(c.exchange.interval, Interval::M1);
            assert_eq!(c.engine.history_len, 500);
            assert_eq!(
                c.engine.delist_exit(),
                std::time::Duration::from_secs(24 * 3600)
            );
            assert_eq!(c.exchange.http_timeout_secs, 10);
            assert_eq!(c.exchange.max_outage_secs, 600);
            assert!(c.exchange.user_stream);
            assert_eq!(c.strategy.params["quote_amount"].as_str(), Some("100"));
            Ok(())
        });
    }

    #[test]
    fn log_rotation_defaults_and_keep_zero_fails() {
        // Config loading reads BOT_* env vars: hold the jail, as the
        // tests that set them do (else a parallel one leaks in).
        Jail::expect_with(|_| {
            let c = parse(MIN).unwrap();
            assert_eq!((c.log.max_mb, c.log.keep), (100, 5));
            let c = parse(&format!("{MIN}\n[log]\nmax_mb = 0\nkeep = 2\n")).unwrap();
            assert_eq!((c.log.max_mb, c.log.keep), (0, 2));
            let e = parse(&format!("{MIN}\n[log]\nkeep = 0\n")).unwrap_err();
            assert!(format!("{e:#}").contains("log.keep"), "{e:#}");
            Ok(())
        });
    }

    #[test]
    fn log_level_loads_and_bad_filters_fail() {
        Jail::expect_with(|_| {
            assert_eq!(parse(MIN).unwrap().log.level, None);
            let c = parse(&format!("{MIN}\n[log]\nlevel = \"debug,sqlx=error\"")).unwrap();
            assert_eq!(c.log.level.as_deref(), Some("debug,sqlx=error"));
            let err = parse(&format!("{MIN}\n[log]\nlevel = \"info,sqlx=loud\"")).unwrap_err();
            assert!(format!("{err:#}").contains("log.level"), "{err:#}");
            Ok(())
        });
    }

    #[test]
    fn log_level_from_env() {
        Jail::expect_with(|j| {
            j.set_env("BOT_LOG__LEVEL", "warn");
            assert_eq!(parse(MIN).unwrap().log.level.as_deref(), Some("warn"));
            Ok(())
        });
    }

    #[test]
    fn log_format_and_file_load() {
        Jail::expect_with(|j| {
            let c = parse(MIN).unwrap();
            assert_eq!((c.log.format, c.log.file), (LogFormat::Text, None));
            let c = parse(&format!(
                "{MIN}\n[log]\nformat = \"json\"\nfile = \"data/logs/run.jsonl\""
            ))
            .unwrap();
            assert_eq!(c.log.format, LogFormat::Json);
            assert_eq!(c.log.file, Some(PathBuf::from("data/logs/run.jsonl")));
            let err = parse(&format!("{MIN}\n[log]\nformat = \"xml\"")).unwrap_err();
            assert!(format!("{err:#}").contains("xml"), "{err:#}");
            j.set_env("BOT_LOG__FORMAT", "json");
            assert_eq!(parse(MIN).unwrap().log.format, LogFormat::Json);
            Ok(())
        });
    }

    /// RUST_LOG wins, then the config, then the default; an invalid
    /// RUST_LOG is skipped rather than half-applied.
    #[test]
    fn log_filter_precedence() {
        let d = "info,sqlx=warn";
        assert_eq!(log_filter(None, None, d), d);
        assert_eq!(log_filter(None, Some("debug"), d), "debug");
        assert_eq!(log_filter(Some("trace".into()), Some("debug"), d), "trace");
        assert_eq!(log_filter(Some("x=loud".into()), Some("debug"), d), "debug");
    }

    /// The reported error: `interval = "1s"` must load.
    #[test]
    fn one_second_interval_loads() {
        Jail::expect_with(|_| {
            let c = parse(&MIN.replace("[exchange]", "[exchange]\ninterval = \"1s\"")).unwrap();
            assert_eq!(c.exchange.interval, Interval::S1);
            Ok(())
        });
    }

    /// Off by default. Enabled: needs the live network, a ratio in (0, 1),
    /// a term for a locked product; then it maps to the sweep's settings.
    #[test]
    fn earn_is_off_by_default_and_live_only() {
        Jail::expect_with(|_| {
            assert!(parse(MIN).unwrap().earn.to_exchange().is_none());
            let with = |net: &str, earn: &str| {
                parse(&format!(
                    "{}\n[earn]\n{earn}",
                    MIN.replace("[exchange]", &format!("[exchange]\nnetwork = \"{net}\""))
                ))
            };
            let err = |r: anyhow::Result<Config>| r.unwrap_err().to_string();
            assert!(err(with("demo", "enabled = true\nratio = \"0.1\"")).contains("live"));
            assert!(err(with("live", "enabled = true")).contains("ratio"));
            assert!(err(with("live", "enabled = true\nratio = \"1\"")).contains("(0, 1)"));
            assert!(
                with("live", "enabled = true\nratio = 0.1").is_err(),
                "float"
            );
            assert!(
                err(with(
                    "live",
                    "enabled = true\nratio = \"0.1\"\nproduct = \"locked\""
                ))
                .contains("locked_days")
            );
            let c = with(
                "live",
                "enabled = true\nratio = \"0.1\"\nproduct = \"locked\"\nlocked_days = 30",
            )
            .unwrap();
            let e = c.earn.to_exchange().unwrap();
            assert_eq!(e.ratio, Decimal::new(1, 1));
            assert_eq!(e.band, Decimal::new(1, 2));
            assert_eq!(
                e.product,
                exchange::binance::earn::EarnProduct::Locked { days: 30 }
            );
            assert_eq!(e.every, std::time::Duration::from_secs(3600));
            Ok(())
        });
    }

    #[test]
    fn metrics_are_off_and_loopback_by_default() {
        Jail::expect_with(|_| {
            let c = parse(MIN).unwrap();
            assert!(!c.metrics.enabled && !c.metrics.include_money);
            assert_eq!(c.metrics.listen.to_string(), "127.0.0.1:9184");
            Ok(())
        });
    }

    #[test]
    fn api_is_off_and_loopback_by_default() {
        Jail::expect_with(|_| {
            let c = parse(MIN).unwrap();
            assert!(!c.api.enabled);
            assert_eq!(c.api.listen.to_string(), "127.0.0.1:9185");
            Ok(())
        });
    }

    #[test]
    fn public_api_needs_consent_and_a_token() {
        Jail::expect_with(|_| {
            let public = format!("{MIN}\n[api]\nenabled = true\nlisten = \"0.0.0.0:9185\"\n");
            assert!(parse(&public).is_err(), "no allow_public");
            let c = parse(&format!("{public}allow_public = true\n")).unwrap();
            assert!(api_token(&c.api, None).is_err(), "no token");
            assert!(api_token(&c.api, Some("  ".into())).is_err(), "blank token");
            assert_eq!(
                api_token(&c.api, Some("t".into())).unwrap().as_deref(),
                Some("t")
            );
            // Loopback: optional, enforced if set.
            let local = ApiSection::default();
            assert_eq!(api_token(&local, None).unwrap(), None);
            assert_eq!(
                api_token(&local, Some("t".into())).unwrap().as_deref(),
                Some("t")
            );
            Ok(())
        });
    }

    /// The token's env var must not collide with the BOT_ config layer.
    #[test]
    fn api_token_var_is_outside_the_config_prefix() {
        Jail::expect_with(|jail| {
            jail.set_env(API_TOKEN_VAR, "t");
            assert!(parse(MIN).is_ok());
            Ok(())
        });
    }

    #[test]
    fn public_metrics_need_explicit_consent() {
        Jail::expect_with(|_| {
            let public = format!("{MIN}\n[metrics]\nenabled = true\nlisten = \"0.0.0.0:9184\"\n");
            assert!(parse(&public).is_err());
            let consented = format!("{public}allow_public = true\n");
            assert!(parse(&consented).is_ok());
            Ok(())
        });
    }

    #[test]
    fn each_network_gets_its_own_default_database() {
        use crate::preflight::Route;
        let url = |db: &DbSection, n| Route::Spot(n).books_url(db, None).unwrap();
        let d = DbSection::default();
        assert_eq!(
            url(&d, Network::Testnet),
            "sqlite://data/testnet.db?mode=rwc"
        );
        assert_eq!(url(&d, Network::Demo), "sqlite://data/demo.db?mode=rwc");
        assert_eq!(url(&d, Network::Live), "sqlite://data/live.db?mode=rwc");
        let set = DbSection {
            url: Some("mysql://bot@db/bot".into()),
        };
        assert_eq!(url(&set, Network::Live), "mysql://bot@db/bot");
    }

    /// A bot name becomes part of file names: lowercase letters, digits,
    /// `_` and `-` only, 1 to 64 of them.
    #[test]
    fn a_bot_name_is_safe_in_a_file_name() {
        Jail::expect_with(|_| {
            let named = |n: &str| parse(&format!("name = {n:?}\n{MIN}"));
            assert_eq!(
                named("btc-trend_2").unwrap().name.as_deref(),
                Some("btc-trend_2")
            );
            for bad in ["", "Upper", "../x", "a b", "a.b", &"x".repeat(65)] {
                assert!(named(bad).is_err(), "{bad:?}");
            }
            assert!(parse(MIN).unwrap().name.is_none());
            Ok(())
        });
    }

    #[test]
    fn secret_in_file_is_rejected() {
        Jail::expect_with(|_| {
            let with_key = MIN.replace("[exchange]", "[exchange]\napi_key = \"abc\"");
            assert!(parse(&with_key).is_err());
            Ok(())
        });
    }

    #[test]
    fn typos_and_empty_whitelist_fail() {
        Jail::expect_with(|_| {
            assert!(parse(&MIN.replace("[exchange]", "[exchange]\nnetwrok = \"demo\"")).is_err());
            // The old boolean is gone; a stale config must not load.
            assert!(parse(&MIN.replace("[exchange]", "[exchange]\ntestnet = true")).is_err());
            assert!(
                parse(&MIN.replace("[exchange]", "[exchange]\nnetwork = \"mainnet\"")).is_err()
            );
            assert!(parse(&MIN.replace(r#"["binance:BTCUSDT"]"#, "[]")).is_err());
            assert!(
                parse(&MIN.replace("[exchange]", "[exchange]\nhttp_timeout_secs = 0")).is_err()
            );
            Ok(())
        });
    }

    #[test]
    fn env_overrides_file() {
        Jail::expect_with(|jail| {
            jail.set_env("BOT_EXCHANGE__NETWORK", "live");
            jail.set_env("BOT_MODE", "live");
            jail.set_env("BOT_CONFIG", "ignored.toml");
            jail.set_env("BOT_EXCHANGE__HTTP_TIMEOUT_SECS", "30");
            let c = parse(MIN).unwrap();
            assert_eq!(c.exchange.http_timeout_secs, 30);
            assert_eq!(c.exchange.network, Network::Live);
            assert_eq!(c.mode, Mode::Live);
            Ok(())
        });
    }

    /// Loading a config merges `BOT_*` env vars, and `env_overrides_file`
    /// sets some (`BOT_MODE=live`) inside figment's `Jail`. A test that
    /// loads one without holding the jail reads them when the two run in
    /// parallel: CI failed that way (an `[etoro] cfd` config read as live).
    /// So every test here that loads a config holds the jail.
    #[test]
    fn config_loading_tests_hold_the_env_jail() {
        let src = include_str!("config.rs");
        let tests = &src[src.find("#[cfg(test)]").unwrap()..];
        let mut unjailed = Vec::new();
        let mut rest = tests;
        while let Some(at) = rest.find("#[test]") {
            rest = &rest[at + "#[test]".len()..];
            let name_at = rest.find("fn ").unwrap() + 3;
            let name: String = rest[name_at..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            let open = rest.find('{').unwrap();
            let mut depth = 0;
            let mut end = open;
            for (i, c) in rest[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    end = open + i;
                    break;
                }
            }
            let body = &rest[open..end];
            let loads = ["parse(", "Config::load", "from_figment"]
                .iter()
                .any(|p| body.contains(p));
            if loads
                && !body.contains("Jail::expect_with")
                && name != "config_loading_tests_hold_the_env_jail"
            {
                unjailed.push(name);
            }
        }
        assert!(
            unjailed.is_empty(),
            "load a config outside the jail: {unjailed:?}"
        );
    }

    #[test]
    fn explicit_missing_file_errors() {
        // Config loading reads BOT_* env vars: hold the jail, as the
        // tests that set them do (else a parallel one leaks in).
        Jail::expect_with(|_| {
            assert!(Config::load(Some(Path::new("/nonexistent/config.toml"))).is_err());
            Ok(())
        });
    }

    /// Every file in `config/examples/` is a valid config whose strategy
    /// builds from its params, and every registered strategy has one, so
    /// the examples can't rot or fall behind the registry. An example for a
    /// strategy behind a feature this build lacks is skipped; `make check`
    /// builds with the features on, so it is still tested.
    #[test]
    fn strategy_examples_load_and_cover_every_strategy() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/examples");
        let mut covered = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "toml") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // In a jail, so no `BOT_*` variable in the shell leaks in.
            let mut loaded = None;
            Jail::expect_with(|_| {
                loaded = Some(parse(&text).unwrap_or_else(|e| panic!("{}: {e:#}", path.display())));
                Ok(())
            });
            let mut c = loaded.unwrap();
            if !strategy::names().contains(&c.strategy.name.as_str()) {
                // Behind a cargo feature this build lacks (`rhai`, `lua`).
                continue;
            }
            // A script path is relative to the working directory, which
            // for `run` is the repo root.
            if let Some(toml::Value::String(script)) = c.strategy.params.get_mut("script") {
                *script = dir.join("../..").join(&*script).display().to_string();
            }
            let params = strategy::Params::new(c.strategy.params);
            strategy::build(&c.strategy.name, &params)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert_eq!(
                path.file_stem().unwrap().to_str().unwrap(),
                c.strategy.name,
                "an example is named after its strategy"
            );
            covered.push(c.strategy.name);
        }
        covered.sort();
        let mut all: Vec<String> = strategy::names().into_iter().map(str::to_owned).collect();
        all.sort();
        assert_eq!(covered, all, "one example per registered strategy");
    }

    /// Venue and topic examples (`config/examples/<dir>/`: `etoro`,
    /// `macro`): every run config loads and its strategy builds; every
    /// `params/<strategy>-<what>.toml` builds the strategy its name starts
    /// with (a `script` path taken from the repo root; a strategy behind a
    /// feature this build lacks skipped, as above). Not part of the
    /// one-per-strategy set above.
    #[test]
    fn venue_examples_load() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/examples");
        let mut seen = 0;
        for venue in std::fs::read_dir(&root).unwrap() {
            let venue = venue.unwrap().path();
            if !venue.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(&venue).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_none_or(|e| e != "toml") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let mut loaded = None;
                Jail::expect_with(|_| {
                    loaded =
                        Some(parse(&text).unwrap_or_else(|e| panic!("{}: {e:#}", path.display())));
                    Ok(())
                });
                let c = loaded.unwrap();
                strategy::build(&c.strategy.name, &strategy::Params::new(c.strategy.params))
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                seen += 1;
            }
            let params = venue.join("params");
            if params.is_dir() {
                for entry in std::fs::read_dir(&params).unwrap() {
                    let path = entry.unwrap().path();
                    let stem = path.file_stem().unwrap().to_str().unwrap().to_owned();
                    let name = stem.split('-').next().unwrap();
                    if !strategy::names().contains(&name) {
                        continue;
                    }
                    let mut table: toml::Table = std::fs::read_to_string(&path)
                        .unwrap()
                        .parse()
                        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                    if let Some(toml::Value::String(script)) = table.get_mut("script") {
                        *script = root.join("../..").join(&*script).display().to_string();
                    }
                    // As `backtest --params` does with its `--symbol`s:
                    // here the file's own symbols, on the directory's venue.
                    let on: VenueId = if venue.ends_with("etoro") {
                        "etoro"
                    } else {
                        "binance"
                    }
                    .parse()
                    .unwrap();
                    let mut bare = Vec::new();
                    for (k, v) in &table {
                        if k != "script" {
                            symbol_strings(v, &mut bare);
                        }
                    }
                    let universe = crate::symbols::qualify(&bare, &on).unwrap();
                    crate::symbols::qualify_params(&mut table, &universe)
                        .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
                    let p = strategy::Params::new(table);
                    strategy::build(name, &p).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                    seen += 1;
                }
            }
        }
        assert!(seen >= 5, "the eToro examples are found ({seen})");
    }

    /// Strings in `v` written like a bare symbol (`BTCUSDT`, `AAPL.RTH`).
    fn symbol_strings(v: &toml::Value, out: &mut Vec<String>) {
        let symbol = |s: &str| {
            !s.is_empty()
                && s.chars().any(|c| c.is_ascii_uppercase())
                && s.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '.')
        };
        match v {
            toml::Value::String(s) if symbol(s) => out.push(s.clone()),
            toml::Value::Array(a) => a.iter().for_each(|x| symbol_strings(x, out)),
            toml::Value::Table(t) => t.iter().for_each(|(k, x)| {
                if symbol(k) {
                    out.push(k.clone());
                }
                symbol_strings(x, out);
            }),
            _ => {}
        }
    }

    /// Both kill-switch fields or neither; the drawdown in (0, 1), the
    /// capital positive and a string.
    #[test]
    fn kill_switch_fields_go_together_and_are_checked() {
        // Config loading reads BOT_* env vars: hold the jail, as the
        // tests that set them do (else a parallel one leaks in).
        Jail::expect_with(|_| {
            let with = |extra: &str| parse(&format!("{MIN}\n[engine]\n{extra}"));
            let ok = with("kill_drawdown = \"0.25\"\nkill_capital = \"1000\"").unwrap();
            assert_eq!(
                ok.engine.kill_switch(),
                Some(engine::KillSwitch {
                    capital: Notional::new(Decimal::new(1000, 0)),
                    max_drawdown: Decimal::new(25, 2),
                })
            );
            assert_eq!(with("").unwrap().engine.kill_switch(), None);
            for bad in [
                "kill_drawdown = \"0.25\"",
                "kill_capital = \"1000\"",
                "kill_drawdown = \"1\"\nkill_capital = \"1000\"",
                "kill_drawdown = \"0.25\"\nkill_capital = \"0\"",
                "kill_drawdown = 0.25\nkill_capital = \"1000\"",
            ] {
                assert!(with(bad).is_err(), "{bad}");
            }
            Ok(())
        });
    }

    /// `[engine] daily_loss`: a positive string, flatten off unless asked;
    /// a bare number, zero, a negative amount or a flatten without a
    /// limit refused.
    #[test]
    fn the_daily_loss_limit_is_a_positive_string() {
        Jail::expect_with(|_| {
            let with = |extra: &str| parse(&format!("{MIN}\n[engine]\n{extra}"));
            assert_eq!(
                with("daily_loss = \"50\"").unwrap().engine.daily_loss(),
                Some(engine::DailyLoss {
                    limit: Notional::new(Decimal::new(50, 0)),
                    flatten: false,
                })
            );
            assert_eq!(
                with("daily_loss = \"50\"\ndaily_loss_flatten = true")
                    .unwrap()
                    .engine
                    .daily_loss()
                    .map(|d| d.flatten),
                Some(true)
            );
            assert_eq!(with("").unwrap().engine.daily_loss(), None);
            for bad in [
                "daily_loss = 50",
                "daily_loss = \"0\"",
                "daily_loss = \"-5\"",
                "daily_loss_flatten = true",
            ] {
                assert!(with(bad).is_err(), "{bad}");
            }
            Ok(())
        });
    }

    /// `[engine] stale_after_bars`: a whole number ≥ 1; 0 or a string
    /// refused; unset = off.
    #[test]
    fn stale_after_bars_is_at_least_one() {
        Jail::expect_with(|_| {
            let with = |extra: &str| parse(&format!("{MIN}\n[engine]\n{extra}"));
            assert_eq!(
                with("stale_after_bars = 3")
                    .unwrap()
                    .engine
                    .stale_after_bars,
                Some(3)
            );
            assert_eq!(with("").unwrap().engine.stale_after_bars, None);
            assert!(with("stale_after_bars = 0").is_err());
            assert!(with("stale_after_bars = \"3\"").is_err());
            Ok(())
        });
    }

    /// `[limits] max_exposure`: a positive string; a bare number, zero or
    /// an unknown key refused.
    #[test]
    fn the_exposure_budget_is_a_positive_string() {
        Jail::expect_with(|_| {
            let with = |extra: &str| parse(&format!("{MIN}\n[limits]\n{extra}"));
            let ok = with("max_exposure = \"5000\"").unwrap();
            assert_eq!(
                ok.limits.max_exposure,
                Some(Notional::new(Decimal::new(5000, 0)))
            );
            assert_eq!(with("").unwrap().limits.max_exposure, None);
            for bad in [
                "max_exposure = 5000",
                "max_exposure = \"0\"",
                "max_exposure = \"-1\"",
                "max_exposre = \"5000\"",
            ] {
                assert!(with(bad).is_err(), "{bad}");
            }
            Ok(())
        });
    }

    /// `[limits.groups.<name>]`: bare symbols take their whitelist entry,
    /// groups come out in name order, an instrument may sit in two; an
    /// unknown symbol, a symbol twice, an empty list, a bad name, a bare
    /// number or a zero amount refused.
    #[test]
    fn exposure_groups_resolve_against_the_whitelist() {
        Jail::expect_with(|_| {
            let with = |groups: &str| {
                parse(&format!(
                    r#"
                    whitelist = ["BTCUSDT", "ETHUSDT", "SOLUSDT"]
                    [exchange]
                    [strategy]
                    name = "buy_and_hold"
                    params = {{ coin = "BTCUSDT", quote_amount = "100", fee = "0.001", slippage_bps = "5" }}
                    [limits]
                    {groups}
                    "#
                ))
            };
            let ok = with(
                "groups.majors = { symbols = [\"BTCUSDT\", \"binance:ethusdt\"], max_exposure = \"3000\" }\n\
                 groups.alts = { symbols = [\"ethusdt\", \"SOLUSDT\"], max_exposure = \"1000\" }",
            )
            .unwrap();
            let id = |s: &str| -> InstrumentId { format!("binance:{s}").parse().unwrap() };
            assert_eq!(
                ok.limits.groups(),
                [
                    engine::ExposureGroup {
                        name: "alts".into(),
                        instruments: vec![id("ETHUSDT"), id("SOLUSDT")],
                        max_exposure: Notional::new(Decimal::new(1000, 0)),
                    },
                    engine::ExposureGroup {
                        name: "majors".into(),
                        instruments: vec![id("BTCUSDT"), id("ETHUSDT")],
                        max_exposure: Notional::new(Decimal::new(3000, 0)),
                    },
                ]
            );
            assert!(with("").unwrap().limits.groups().is_empty());
            for bad in [
                "groups.x = { symbols = [\"DOGEUSDT\"], max_exposure = \"10\" }",
                "groups.x = { symbols = [\"BTCUSDT\", \"btcusdt\"], max_exposure = \"10\" }",
                "groups.x = { symbols = [], max_exposure = \"10\" }",
                "groups.Big = { symbols = [\"BTCUSDT\"], max_exposure = \"10\" }",
                "groups.x = { symbols = [\"BTCUSDT\"], max_exposure = 10 }",
                "groups.x = { symbols = [\"BTCUSDT\"], max_exposure = \"0\" }",
                "groups.x = { symbols = [\"BTCUSDT\"] }",
                "groups.x = { symbols = [\"BTCUSDT\"], max_exposure = \"10\", net = true }",
            ] {
                assert!(with(bad).is_err(), "{bad}");
            }
            Ok(())
        });
    }

    /// `[exchange] rate_limit_share`: needs a `rate_scope` (a-z 0-9 . _ -,
    /// ≤ 64) and `[limits] share_url`, which it can use without
    /// account_max; a scope without the switch, or the switch without
    /// either, refused.
    #[test]
    fn rate_limit_share_needs_a_scope_and_the_share_redis() {
        Jail::expect_with(|_| {
            let with = |exchange: &str, limits: &str| {
                parse(&format!(
                    "whitelist = [\"binance:BTCUSDT\"]\n[exchange]\n{exchange}\n[limits]\n{limits}\n\
                     [strategy]\nname = \"buy_and_hold\"\nparams = {{ coin = \"binance:BTCUSDT\", \
                     quote_amount = \"100\", fee = \"0.001\", slippage_bps = \"5\" }}"
                ))
            };
            let url = "share_url = \"redis://127.0.0.1:6379/0\"";
            let ok = with("rate_limit_share = true\nrate_scope = \"vps-1\"", url).unwrap();
            assert!(ok.exchange.rate_limit_share);
            assert_eq!(ok.exchange.rate_scope.as_deref(), Some("vps-1"));
            assert!(ok.limits.account_max.is_none());
            let off = with("", "").unwrap();
            assert!(!off.exchange.rate_limit_share);
            for (exchange, limits) in [
                ("rate_limit_share = true", url),
                ("rate_limit_share = true\nrate_scope = \"vps-1\"", ""),
                ("rate_scope = \"vps-1\"", url),
                ("rate_limit_share = true\nrate_scope = \"VPS 1\"", url),
                ("rate_limit_share = true\nrate_scope = \"\"", url),
                ("", url),
            ] {
                assert!(with(exchange, limits).is_err(), "{exchange} / {limits}");
            }
            Ok(())
        });
    }

    /// `[limits] share_url`: with account_max only; `rediss://` anywhere,
    /// `redis://` to loopback only; no password in the URL (it names
    /// none of it in the error); the password variable defaults to
    /// TRADEBOT_SHARE_PASSWORD, may be renamed, never to BOT_* or a bad
    /// name, and isn't allowed without share_url.
    #[test]
    fn the_shared_reservations_redis_is_tls_off_loopback() {
        Jail::expect_with(|_| {
            let with =
                |extra: &str| parse(&format!("{MIN}\n[limits]\naccount_max = \"5000\"\n{extra}"));
            let ok = with("share_url = \"rediss://cache.example.net:6380/0\"").unwrap();
            assert_eq!(
                ok.limits.share_password_var().as_deref(),
                Some(SHARE_PASSWORD_VAR)
            );
            assert!(!ok.limits.share_is_loopback());
            let local = with("share_url = \"redis://127.0.0.1:6379/1\"").unwrap();
            assert!(local.limits.share_is_loopback());
            let named = with(
                "share_url = \"rediss://cache.example.net\"\nshare_password_env = \"BOTS_REDIS_PW\"",
            )
            .unwrap();
            assert_eq!(
                named.limits.share_password_var().as_deref(),
                Some("BOTS_REDIS_PW")
            );
            assert_eq!(with("").unwrap().limits.share_password_var(), None);
            for bad in [
                "share_url = \"redis://10.1.2.3:6379\"",
                "share_url = \"rediss://:hunter2@cache.example.net\"",
                "share_url = \"rediss://cache.example.net/#insecure\"",
                "share_url = \"https://cache.example.net\"",
                "share_url = \"rediss://cache.example.net\"\nshare_password_env = \"BOT_PW\"",
                "share_url = \"rediss://cache.example.net\"\nshare_password_env = \"pw\"",
                "share_password_env = \"PW\"",
            ] {
                let e = with(bad).unwrap_err();
                assert!(!format!("{e:#}").contains("hunter2"), "{e:#}");
            }
            let e = parse(&format!(
                "{MIN}\n[limits]\nshare_url = \"rediss://cache.example.net\""
            ))
            .unwrap_err();
            assert!(format!("{e:#}").contains("account_max"), "{e:#}");
            Ok(())
        });
    }

    /// `[etoro] cfd` with local fills (default) is a paper run: it needs
    /// `[paper]` and refuses `mode = "live"`; `cfd_fills = "venue"` sends
    /// orders, gated like any eToro run.
    #[test]
    fn etoro_cfd_needs_paper_and_refuses_live() {
        // Config loading reads BOT_* env vars: hold the jail, as the
        // tests that set them do (else a parallel one leaks in).
        Jail::expect_with(|_| {
            let base = |mode: &str, paper: bool| {
                format!(
                    "{mode}\nwhitelist = [\"etoro:KO\"]\n[exchange]\nvenue = \"etoro\"\ninterval = \"1d\"\n\
                 [strategy]\nname = \"buy_and_hold\"\nparams = {{ coin = \"etoro:KO\", quote_amount = \"100\", \
                 fee = \"0.0015\", slippage_bps = \"5\" }}\n[etoro]\ncfd = true\n{}",
                    if paper {
                        "[paper]\ninitial_cash = \"1000\"\nfee = \"0.0015\"\nslippage_bps = \"5\""
                    } else {
                        ""
                    }
                )
            };
            let ok = parse(&base("", true)).unwrap();
            assert!(ok.etoro.as_ref().unwrap().cfd);
            let e = parse(&base("", false)).unwrap_err().to_string();
            assert!(e.contains("[paper]"), "{e}");
            let e = format!("{:#}", parse(&base("mode = \"live\"", true)).unwrap_err());
            assert!(e.contains("paper run"), "{e}");
            // Orders on the account: no [paper] needed, live allowed (the
            // run's gate asks for the locks); cfd_fills alone is refused.
            let venue = |b: String| b.replace("cfd = true", "cfd = true\ncfd_fills = \"venue\"");
            let v = parse(&venue(base("mode = \"live\"", false))).unwrap();
            assert_eq!(v.etoro.unwrap().cfd_fills, CfdFills::Venue);
            let alone = base("", false).replace("cfd = true", "cfd_fills = \"venue\"");
            let e = format!("{:#}", parse(&alone).unwrap_err());
            assert!(e.contains("needs etoro.cfd"), "{e}");
            Ok(())
        });
    }

    /// `[indicators]`: off by default; known keys, none twice, a poll of
    /// at least 5 minutes.
    #[test]
    fn indicator_series_are_checked() {
        // Config loading reads BOT_* env vars: hold the jail, as the
        // tests that set them do (else a parallel one leaks in).
        Jail::expect_with(|_| {
            use crate::macro_data::Indicator;
            let with = |extra: &str| parse(&format!("{MIN}\n[indicators]\n{extra}"));
            assert!(parse(MIN).unwrap().indicators.checked().unwrap().is_empty());
            let c = with("series = [\"vix\", \"sp500\"]").unwrap();
            assert_eq!(
                c.indicators.checked().unwrap(),
                vec![Indicator::Vix, Indicator::Sp500]
            );
            assert_eq!(c.indicators.poll_minutes, 60);
            assert_eq!(c.indicators.data_dir, PathBuf::from("data"));
            for bad in [
                "series = [\"VIX\"]",
                "series = [\"vix\", \"vix\"]",
                "series = [\"vix\"]\npoll_minutes = 4",
                "serie = [\"vix\"]",
            ] {
                assert!(with(bad).is_err(), "{bad}");
            }
            Ok(())
        });
    }

    /// Bare symbols take `exchange.venue`, in the whitelist and in the
    /// params that name them; a param naming no whitelisted symbol stays.
    #[test]
    fn bare_symbols_take_the_configured_venue() {
        // Config loading reads BOT_* env vars: hold the jail, as the
        // tests that set them do (else a parallel one leaks in).
        Jail::expect_with(|_| {
            let c = parse(
            r#"
            whitelist = ["QQQ", "MSFT"]
            [exchange]
            venue = "etoro"
            network = "demo"
            [strategy]
            name = "top_k_momentum"
            params = { coins = ["QQQ", "msft"], k = 1, lookback = 2, capital = "100", band = "0.05", fee = "0.001", slippage_bps = "5" }
            "#,
        )
        .unwrap();
            let want: Vec<InstrumentId> =
                vec!["etoro:QQQ".parse().unwrap(), "etoro:MSFT".parse().unwrap()];
            assert_eq!(c.whitelist, want);
            assert_eq!(
                c.strategy.params["coins"],
                toml::Value::Array(vec!["etoro:QQQ".into(), "etoro:MSFT".into()])
            );
            let other = parse(
                r#"
            whitelist = ["binance:BTCUSDT"]
            [exchange]
            [strategy]
            name = "buy_and_hold"
            params = { coin = "ETHUSDT", quote_amount = "100", fee = "0.001", slippage_bps = "5" }
            "#,
            )
            .unwrap();
            assert_eq!(
                other.strategy.params["coin"],
                toml::Value::from("ETHUSDT"),
                "not in the whitelist: left as written"
            );
            Ok(())
        });
    }

    #[test]
    fn the_dashboard_needs_the_api() {
        // Config loading reads BOT_* env vars: hold the jail, as the
        // tests that set them do (else a parallel one leaks in).
        Jail::expect_with(|_| {
            assert!(parse(&format!("{MIN}\n[api]\ndashboard = true")).is_err());
            let c = parse(&format!("{MIN}\n[api]\nenabled = true\ndashboard = true")).unwrap();
            assert!(c.api.dashboard);
            Ok(())
        });
    }

    #[test]
    fn example_config_loads() {
        Jail::expect_with(|_| {
            let text = include_str!("../../../config/config.example.toml");
            parse(text).unwrap();
            Ok(())
        });
    }
}
