//! On-disk kline and instrument cache under `data/` (gitignored).
//!
//! Layout: `klines/<venue>/<SYMBOL>-<interval>.jsonl` (one candle per line,
//! money as strings) and `instruments/<venue>/<SYMBOL>.json`. Reads go back
//! through the core constructors, so a hand-edited or truncated cache is an
//! error, not a silently wrong backtest. After the first fetch, backtests
//! run fully offline.
//!
//! Bars may come from a data source other than the venue
//! ([`crate::source`]): cached under the source's own directory, read in
//! place of the venue's through [`DataDir::with_sourcing`].

use crate::fees::{FeeKind, VenueFee};
use crate::source::{BarSourcing, recut};
use async_trait::async_trait;
use bot_core::{Candle, Instrument, InstrumentId, Interval, Symbol, Timestamp};
use exchange::ExchangeError;
use exchange::binance::PublicClient;
use exchange::max::public::MaxPublicClient;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DataError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Nothing cached; run `fetch-data` first.
    #[error("no cached data at {0}; run fetch-data first")]
    Missing(PathBuf),
    #[error("{path}:{line}: {reason}")]
    Corrupt {
        path: PathBuf,
        line: usize,
        reason: String,
    },
    #[error(transparent)]
    Exchange(#[from] ExchangeError),
    /// A stand-in source would leave a gap between the cache and what it
    /// served (gaps inside the cache are never filled later).
    #[error("{0}")]
    Hole(String),
}

pub(crate) fn io(path: &Path) -> impl FnOnce(std::io::Error) -> DataError + '_ {
    move |source| DataError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Root of the cache (normally `data/`).
#[derive(Clone, Debug)]
pub struct DataDir {
    pub(crate) root: PathBuf,
    /// Bars of these venue instruments read from a source's series.
    sourcing: Option<Arc<BarSourcing>>,
}

impl DataDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            sourcing: None,
        }
    }

    /// This cache, but the bars of every instrument `sourcing` maps are
    /// read from the source's series (cached by [`fetch_bars`]) and
    /// [`recut`] to the venue's instrument and day: [`read_klines`] and
    /// [`load_klines`] (so backtests, warm-up and regimes) see them.
    /// Filters, fees, funding and the rest stay the venue's. Never use it to
    /// fetch: writes still go to the venue's own files.
    ///
    /// [`read_klines`]: Self::read_klines
    /// [`load_klines`]: Self::load_klines
    pub fn with_sourcing(mut self, sourcing: BarSourcing) -> Self {
        self.sourcing = Some(Arc::new(sourcing));
        self
    }

    /// Where `id`'s bars are read from: its source's series when sourced
    /// (the file [`read_klines`](Self::read_klines) reads).
    pub fn bars_path(&self, id: &InstrumentId, interval: Interval) -> PathBuf {
        match self.sourcing.as_ref().and_then(|s| s.series.get(id)) {
            Some(s) => self.klines_path(&s.from, interval),
            None => self.klines_path(id, interval),
        }
    }

    fn klines_path(&self, id: &InstrumentId, interval: Interval) -> PathBuf {
        self.root
            .join("klines")
            .join(id.venue().as_str())
            .join(format!("{}-{}.jsonl", id.symbol(), interval.code()))
    }

    fn instrument_path(&self, id: &InstrumentId) -> PathBuf {
        self.root
            .join("instruments")
            .join(id.venue().as_str())
            .join(format!("{}.json", id.symbol()))
    }

    /// Every cached candle for `id` at `interval`, oldest first. Empty if
    /// nothing is cached. Errors if a line doesn't decode to a valid candle
    /// of this instrument and interval, or open times don't strictly
    /// increase. A sourced `id` ([`with_sourcing`](Self::with_sourcing)):
    /// the source's bars as `id`'s.
    pub fn read_klines(
        &self,
        id: &InstrumentId,
        interval: Interval,
    ) -> Result<Vec<Candle>, DataError> {
        let Some((sourcing, series)) = self
            .sourcing
            .as_ref()
            .and_then(|s| s.series.get(id).map(|x| (s, x)))
        else {
            return self.read_series(self.klines_path(id, interval), id, interval);
        };
        let path = self.klines_path(&series.from, interval);
        let bars = self.read_series(path.clone(), &series.from, interval)?;
        recut(bars, id, sourcing.day_cut, series.regular_hours).map_err(|e| DataError::Corrupt {
            path,
            line: 0,
            reason: format!("as {id}: {e}"),
        })
    }

    /// A series file of `id`'s bars at `interval` (klines, mark bars).
    pub(crate) fn read_series(
        &self,
        path: PathBuf,
        id: &InstrumentId,
        interval: Interval,
    ) -> Result<Vec<Candle>, DataError> {
        let file = match fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io(&path)(e)),
        };
        let mut out: Vec<Candle> = Vec::new();
        for (n, line) in BufReader::new(file).lines().enumerate() {
            let line = line.map_err(io(&path))?;
            let corrupt = |reason: String| DataError::Corrupt {
                path: path.clone(),
                line: n + 1,
                reason,
            };
            let c: Candle = serde_json::from_str(&line).map_err(|e| corrupt(e.to_string()))?;
            if c.instrument != *id || c.interval != interval {
                return Err(corrupt("candle for another instrument or interval".into()));
            }
            if out.last().is_some_and(|prev| prev.open_time >= c.open_time) {
                return Err(corrupt("open times not strictly increasing".into()));
            }
            out.push(c);
        }
        Ok(out)
    }

    /// Replaces the cache for one series. Writes a temp file and renames it,
    /// so a crash mid-write never leaves a truncated cache.
    pub fn write_klines(
        &self,
        id: &InstrumentId,
        interval: Interval,
        candles: &[Candle],
    ) -> Result<(), DataError> {
        self.write_series(self.klines_path(id, interval), candles)
    }

    pub(crate) fn write_series(&self, path: PathBuf, candles: &[Candle]) -> Result<(), DataError> {
        let mut buf = Vec::new();
        for c in candles {
            serde_json::to_writer(&mut buf, c).map_err(|e| DataError::Corrupt {
                path: path.clone(),
                line: 0,
                reason: e.to_string(),
            })?;
            buf.push(b'\n');
        }
        write_atomic(&path, &buf)
    }

    /// Cached candles with `from <= open_time < to`. `Missing` if the series
    /// was never fetched.
    pub fn load_klines(
        &self,
        id: &InstrumentId,
        interval: Interval,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<Vec<Candle>, DataError> {
        let all = self.read_klines(id, interval)?;
        if all.is_empty() {
            return Err(DataError::Missing(self.bars_path(id, interval)));
        }
        Ok(all
            .into_iter()
            .filter(|c| c.open_time >= from && c.open_time < to)
            .collect())
    }

    /// Cached reference data for `id`.
    pub fn read_instrument(&self, id: &InstrumentId) -> Result<Instrument, DataError> {
        let path = self.instrument_path(id);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(DataError::Missing(path));
            }
            Err(e) => return Err(io(&path)(e)),
        };
        let i: Instrument = serde_json::from_str(&text).map_err(|e| DataError::Corrupt {
            path: path.clone(),
            line: 1,
            reason: e.to_string(),
        })?;
        if i.id != *id {
            return Err(DataError::Corrupt {
                path,
                line: 1,
                reason: "instrument file for another id".into(),
            });
        }
        Ok(i)
    }

    pub fn write_instrument(&self, i: &Instrument) -> Result<(), DataError> {
        let path = self.instrument_path(&i.id);
        let text = serde_json::to_vec_pretty(i).map_err(|e| DataError::Corrupt {
            path: path.clone(),
            line: 0,
            reason: e.to_string(),
        })?;
        write_atomic(&path, &text)
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), DataError> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io(dir))?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = fs::File::create(&tmp).map_err(io(&tmp))?;
    f.write_all(bytes).map_err(io(&tmp))?;
    f.sync_all().map_err(io(&tmp))?;
    fs::rename(&tmp, path).map_err(io(path))
}

/// Where [`fetch`] downloads from: one venue's keyless market data.
#[async_trait]
pub trait HistorySource: Sync {
    /// Today's filters for `symbol` on this venue.
    async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError>;
    /// Closed candles with `start <= open_time < end`, oldest first.
    async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError>;
    /// What the venue charges on `symbol`'s orders, where it says so
    /// (cached for backtests run without `--fee`); `None`: it doesn't.
    async fn fee(&self, _symbol: &Symbol) -> Result<Option<VenueFee>, ExchangeError> {
        Ok(None)
    }
    /// [`klines`](Self::klines), or what another of the venue's sources
    /// served when its history failed ([`Klines::fallback`] says so; what
    /// [`fetch`] calls). Default: `klines`, never a fallback.
    async fn klines_or_fallback(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Klines, ExchangeError> {
        Ok(Klines {
            candles: self.klines(symbol, interval, start, end).await?,
            fallback: None,
        })
    }
}

/// Candles for one range of [`HistorySource::klines_or_fallback`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Klines {
    /// Closed bars with `start <= open_time < end`, oldest first.
    pub candles: Vec<Candle>,
    /// Set when a stand-in source served them.
    pub fallback: Option<Fallback>,
}

/// What a stand-in source reached, for [`fetch`] to judge and the user to
/// read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fallback {
    /// Which source stood in and why (for the note).
    pub source: String,
    /// Open time of its oldest bar, before the cut to the range; `None`:
    /// it served none.
    pub oldest: Option<Timestamp>,
    /// It served everything the venue has: nothing before `oldest` exists.
    pub exhausted: bool,
}

#[async_trait]
impl HistorySource for PublicClient {
    async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        PublicClient::instrument(self, symbol).await
    }
    async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        PublicClient::klines(self, symbol, interval, start, end).await
    }
}

#[async_trait]
impl HistorySource for exchange::etoro::EtoroClient {
    async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        Ok(exchange::etoro::EtoroClient::instrument(self, symbol)
            .await?
            .instrument)
    }
    async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let (id, _, _) = self.lookup(symbol).await?;
        let ours = InstrumentId::new(
            bot_core::VenueId::new(exchange::etoro::VENUE)
                .map_err(|e| ExchangeError::Decode(e.to_string()))?,
            symbol.clone(),
        );
        self.history(id, &ours, interval, start, end).await
    }
    async fn klines_or_fallback(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Klines, ExchangeError> {
        let (id, _, _) = self.lookup(symbol).await?;
        let ours = InstrumentId::new(
            bot_core::VenueId::new(exchange::etoro::VENUE)
                .map_err(|e| ExchangeError::Decode(e.to_string()))?,
            symbol.clone(),
        );
        let got = self
            .history_or_recent(id, &ours, interval, start, end)
            .await?;
        Ok(Klines {
            candles: got.candles,
            fallback: got.fallback.map(|f| Fallback {
                source: format!(
                    "eToro's history endpoint answered HTTP {}; its recent-bars endpoint stood in (newest {} bars)",
                    f.status,
                    exchange::etoro::market::RECENT_MAX
                ),
                oldest: f.oldest,
                exhausted: f.exhausted,
            }),
        })
    }
    async fn fee(&self, symbol: &Symbol) -> Result<Option<VenueFee>, ExchangeError> {
        use exchange::etoro::market::EtoroFee;
        let (id, _, _) = self.lookup(symbol).await?;
        let kind = match self.order_fee(id).await? {
            EtoroFee::PerOrder(amount) => FeeKind::PerOrder { amount },
            EtoroFee::Rate(r) => FeeKind::Rate { maker: r, taker: r },
        };
        Ok(Some(VenueFee {
            kind,
            source: "eToro what-if costs, $1,000 and $10,000 buys".into(),
        }))
    }
}

#[async_trait]
impl HistorySource for MaxPublicClient {
    async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        MaxPublicClient::instrument(self, symbol).await
    }
    async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        MaxPublicClient::klines(self, symbol, interval, start, end).await
    }
    async fn fee(&self, _symbol: &Symbol) -> Result<Option<VenueFee>, ExchangeError> {
        let (maker, taker) = self.base_fees().await?;
        Ok(Some(VenueFee {
            kind: FeeKind::Rate { maker, taker },
            source: "MAX /api/v2/vip_levels/0, VIP 0".into(),
        }))
    }
}

/// OKX's fee needs a key (`/api/v5/account/trade-fee`): `fetch-data`
/// caches none, and backtests take the published Regular-user rate
/// (`cli`'s fallback).
#[async_trait]
impl HistorySource for exchange::okx::OkxPublicClient {
    async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        exchange::okx::OkxPublicClient::instrument(self, symbol).await
    }
    async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        exchange::okx::OkxPublicClient::klines(self, symbol, interval, start, end).await
    }
}

/// Bybit's own fee needs a key (`/v5/account/fee-rate`): `fetch-data`
/// caches the VIP 0 rate Bybit's fee tables publish for the pair's class
/// (crypto, fiat, Adventure Zone / xStocks), labelled unverified.
#[async_trait]
impl HistorySource for exchange::bybit::BybitPublicClient {
    async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        exchange::bybit::BybitPublicClient::instrument(self, symbol).await
    }
    async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        exchange::bybit::BybitPublicClient::klines(self, symbol, interval, start, end).await
    }
    async fn fee(&self, symbol: &Symbol) -> Result<Option<VenueFee>, ExchangeError> {
        let f = self.market(symbol).await?.fee();
        Ok(Some(VenueFee {
            kind: FeeKind::Rate {
                maker: f.maker,
                taker: f.taker,
            },
            source: format!(
                "Bybit VIP 0 {} fee table, help center 2026-12-24 (unverified: its fee \
                 endpoint needs a key)",
                f.table
            ),
        }))
    }
}

/// Hyperliquid's own rate depends on the account (volume tier, staking),
/// read only by its address: `fetch-data` caches the base tier (Tier 0)
/// perps rate the docs publish, labelled unverified.
#[async_trait]
impl HistorySource for exchange::hyperliquid::HyperliquidClient {
    async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        exchange::hyperliquid::HyperliquidClient::instrument(self, symbol).await
    }
    async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        exchange::hyperliquid::HyperliquidClient::klines(self, symbol, interval, start, end).await
    }
    async fn fee(&self, _symbol: &Symbol) -> Result<Option<VenueFee>, ExchangeError> {
        Ok(Some(VenueFee {
            kind: FeeKind::Rate {
                maker: exchange::hyperliquid::BASE_MAKER_FEE,
                taker: exchange::hyperliquid::BASE_TAKER_FEE,
            },
            source: "Hyperliquid base tier perps fee, docs 2026-12-25 (unverified: an \
                     account's rate depends on its volume and staking)"
                .to_owned(),
        }))
    }
}

/// Alpaca publishes no fee endpoint (US stocks trade commission-free):
/// `fetch-data` caches none, and backtests take `cli`'s stated default.
#[async_trait]
impl HistorySource for exchange::alpaca::AlpacaClient {
    async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        exchange::alpaca::AlpacaClient::instrument(self, symbol).await
    }
    async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        self.bars(std::slice::from_ref(symbol), interval, start, end)
            .await
    }
}

#[async_trait]
impl HistorySource for exchange::revolut_x::RevxClient {
    async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        exchange::revolut_x::RevxClient::instrument(self, symbol).await
    }
    async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        self.candles(symbol, interval, start, end).await
    }
    /// The key's account tier, the same for every pair.
    async fn fee(&self, _symbol: &Symbol) -> Result<Option<VenueFee>, ExchangeError> {
        let (maker, taker, tier) = self.spot_fee().await?;
        Ok(Some(VenueFee {
            kind: FeeKind::Rate { maker, taker },
            source: format!("Revolut X fee tiers, your spot tier {tier}"),
        }))
    }
}

/// Where [`fetch_bars`] downloads bars from: a venue ([`HistorySource`])
/// or a data source that only serves bars (Tiingo).
#[async_trait]
pub trait BarSource: Sync {
    /// Closed candles of the source's `symbol` with `start <= open_time <
    /// end`, oldest first, as `<source>:<symbol>`.
    async fn bars(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError>;
    /// [`BarSource::bars`], or a stand-in's bars when the source's own
    /// history fails and it has one (eToro's recent endpoint); default:
    /// no stand-in.
    async fn bars_or_fallback(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Klines, ExchangeError> {
        Ok(Klines {
            candles: self.bars(symbol, interval, start, end).await?,
            fallback: None,
        })
    }
}

#[async_trait]
impl<T: HistorySource + ?Sized> BarSource for T {
    async fn bars(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        self.klines(symbol, interval, start, end).await
    }
    async fn bars_or_fallback(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Klines, ExchangeError> {
        self.klines_or_fallback(symbol, interval, start, end).await
    }
}

#[async_trait]
impl BarSource for exchange::tiingo::TiingoClient {
    async fn bars(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        self.day_bars(symbol, interval, start, end).await
    }
}

/// What one `fetch` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchSummary {
    pub downloaded: usize,
    pub cached: usize,
    /// For the user: a stand-in source used, how far back it reached.
    pub notes: Vec<String>,
}

/// Brings the cache for `id` up to `[from, to)`: rewrites the instrument's
/// filters every time (the venue changes them, and newer fields such as the
/// price band only reach an old file this way), and downloads only the
/// candles before the first or after the last cached one. Gaps inside the cached range are left alone (they are
/// usually real exchange outages).
///
/// A stand-in source ([`Klines::fallback`]) is kept, with a note, unless
/// it would open such a gap: after cached bars, its oldest bar (before the
/// cut to the range) must be at or before the last cached bar's open plus
/// one interval (overlap, or the very next bar), or it must have served all the venue has
/// ([`DataError::Hole`] otherwise, nothing written). Before cached bars or
/// in an empty cache it may reach less far back: a later fetch fills the
/// head.
pub async fn fetch(
    client: &dyn HistorySource,
    dir: &DataDir,
    id: &InstrumentId,
    interval: Interval,
    from: Timestamp,
    to: Timestamp,
) -> Result<FetchSummary, DataError> {
    fetch_reference(client, dir, id).await?;
    fetch_bars(client, dir, id, interval, from, to).await
}

/// The venue half of [`fetch`]: rewrites `id`'s filters and, where the
/// venue states it, its fee. A backtest on another source's bars still
/// trades the venue's instrument.
pub async fn fetch_reference(
    client: &dyn HistorySource,
    dir: &DataDir,
    id: &InstrumentId,
) -> Result<(), DataError> {
    dir.write_instrument(&client.instrument(id.symbol()).await?)?;
    if let Some(fee) = client.fee(id.symbol()).await? {
        dir.write_fee(id, &fee)?;
    }
    Ok(())
}

/// The bars half of [`fetch`]: brings `id`'s series (a venue's, or a
/// source's `<source>:<TICKER>`, asked from `source` by `id`'s symbol) up
/// to `[from, to)`, downloading only before the first or after the last
/// cached bar.
pub async fn fetch_bars<S: BarSource + ?Sized>(
    source: &S,
    dir: &DataDir,
    id: &InstrumentId,
    interval: Interval,
    from: Timestamp,
    to: Timestamp,
) -> Result<FetchSummary, DataError> {
    let mut series: BTreeMap<Timestamp, Candle> = dir
        .read_klines(id, interval)?
        .into_iter()
        .map(|c| (c.open_time, c))
        .collect();
    // (start, end, open of the last cached bar before it)
    let mut ranges = Vec::new();
    match (
        series.keys().next().copied(),
        series.keys().next_back().copied(),
    ) {
        (Some(first), Some(last)) => {
            if from < first {
                ranges.push((from, first, None));
            }
            let after = Timestamp::from_millis(last.as_millis() + 1);
            if after < to {
                ranges.push((after, to, Some(last)));
            }
        }
        _ => ranges.push((from, to, None)),
    }
    let mut downloaded = 0;
    let mut notes = Vec::new();
    for (start, end, last_cached) in ranges {
        let got = source
            .bars_or_fallback(id.symbol(), interval, start, end)
            .await?;
        if let Some(f) = &got.fallback {
            // After cached bars: the stand-in's oldest bar (before its cut
            // to the range) at or before the last cached one overlaps the
            // cache, or is the very next bar on the interval grid; either
            // way no bar can be missing between them. Later than that, a
            // bar may be missing or not (a weekend): unprovable → refused.
            let reached = f.oldest.is_some_and(|o| match last_cached {
                Some(last) => o.as_millis() <= last.as_millis() + interval.as_millis(),
                None => o <= start,
            });
            if last_cached.is_some() && !reached && !f.exhausted {
                return Err(DataError::Hole(format!(
                    "{id} {}: {}, but its oldest bar ({}) is after the cache's last one; \
                     nothing written: try again once the history endpoint answers",
                    interval.code(),
                    f.source,
                    f.oldest.map_or_else(
                        || "none".to_owned(),
                        |t| exchange::etoro::market::iso(t.as_millis())
                    ),
                )));
            }
            let when = |t: Timestamp| exchange::etoro::market::iso(t.as_millis());
            notes.push(match f.oldest {
                Some(o) if reached => format!(
                    "{id} {}: {}; it covers the whole range asked (oldest bar {})",
                    interval.code(),
                    f.source,
                    when(o)
                ),
                Some(o) if f.exhausted => format!(
                    "{id} {}: {}; it served all the venue has, from {}",
                    interval.code(),
                    f.source,
                    when(o)
                ),
                Some(o) => format!(
                    "{id} {}: {}; it reaches back to {} only, older bars wait for the history endpoint (fetch again later)",
                    interval.code(),
                    f.source,
                    when(o)
                ),
                None => format!(
                    "{id} {}: {}; it served no closed bar",
                    interval.code(),
                    f.source
                ),
            });
        }
        for c in got.candles {
            if c.instrument != *id {
                return Err(DataError::Corrupt {
                    path: dir.klines_path(id, interval),
                    line: 0,
                    reason: format!("the source answered {} for {id}", c.instrument),
                });
            }
            downloaded += 1;
            series.insert(c.open_time, c);
        }
    }
    if downloaded > 0 {
        let all: Vec<Candle> = series.into_values().collect();
        dir.write_klines(id, interval, &all)?;
        return Ok(FetchSummary {
            downloaded,
            cached: all.len(),
            notes,
        });
    }
    Ok(FetchSummary {
        downloaded,
        cached: series.len(),
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{btcusdt, candle, temp_dir};

    #[test]
    fn klines_round_trip_and_filter_by_range() {
        let dir = DataDir::new(temp_dir("roundtrip"));
        let id = btcusdt().id.clone();
        let cs: Vec<Candle> = (0..4)
            .map(|i| candle(&id, i, ["100", "101", "99", "100"]))
            .collect();
        dir.write_klines(&id, Interval::H1, &cs).unwrap();
        assert_eq!(dir.read_klines(&id, Interval::H1).unwrap(), cs);
        let mid = dir
            .load_klines(&id, Interval::H1, cs[1].open_time, cs[3].open_time)
            .unwrap();
        assert_eq!(mid, cs[1..3].to_vec());
    }

    #[test]
    fn missing_series_says_fetch_first() {
        let dir = DataDir::new(temp_dir("missing"));
        let err = dir
            .load_klines(
                &btcusdt().id,
                Interval::H1,
                Timestamp::from_millis(0),
                Timestamp::from_millis(1),
            )
            .unwrap_err();
        assert!(matches!(err, DataError::Missing(_)));
    }

    #[test]
    fn corrupt_or_unordered_cache_is_an_error() {
        let root = temp_dir("corrupt");
        let dir = DataDir::new(&root);
        let id = btcusdt().id.clone();
        let cs = vec![
            candle(&id, 1, ["1", "1", "1", "1"]),
            candle(&id, 0, ["1", "1", "1", "1"]),
        ];
        dir.write_klines(&id, Interval::H1, &cs).unwrap();
        assert!(matches!(
            dir.read_klines(&id, Interval::H1),
            Err(DataError::Corrupt { line: 2, .. })
        ));

        // A float where a price string belongs.
        let path = root.join("klines/binance/BTCUSDT-1h.jsonl");
        let line = serde_json::to_string(&cs[1])
            .unwrap()
            .replace("\"open\":\"1\"", "\"open\":1.0");
        fs::write(&path, line).unwrap();
        assert!(matches!(
            dir.read_klines(&id, Interval::H1),
            Err(DataError::Corrupt { line: 1, .. })
        ));
    }

    #[test]
    fn instrument_round_trip() {
        let dir = DataDir::new(temp_dir("instrument"));
        dir.write_instrument(&btcusdt()).unwrap();
        assert_eq!(dir.read_instrument(&btcusdt().id).unwrap(), btcusdt());
    }

    /// A sourced instrument reads the source's own series (cached by
    /// `fetch_bars` under `klines/<source>/`) as its bars, re-cut; the
    /// venue's file is neither read nor written; a missing source series
    /// names the source's path.
    #[tokio::test]
    async fn sourced_bars_come_from_the_sources_own_cache() {
        use crate::source::{BarSourcing, DayCut, SourcedSeries};
        struct Src;
        #[async_trait]
        impl BarSource for Src {
            async fn bars(
                &self,
                symbol: &Symbol,
                _: Interval,
                _: Timestamp,
                _: Timestamp,
            ) -> Result<Vec<Candle>, ExchangeError> {
                let id = InstrumentId::new("tiingo".parse().unwrap(), symbol.clone());
                Ok((0..3)
                    .map(|i| candle(&id, i, ["1", "2", "1", "2"]))
                    .collect())
            }
        }
        let root = temp_dir("sourced");
        let plain = DataDir::new(&root);
        let from: InstrumentId = "tiingo:SPY".parse().unwrap();
        let venue: InstrumentId = "etoro:SPY.RTH".parse().unwrap();
        let (t0, t1) = (
            Timestamp::from_millis(0),
            Timestamp::from_millis(10 * 3_600_000),
        );
        let s = fetch_bars(&Src, &plain, &from, Interval::H1, t0, t1)
            .await
            .unwrap();
        assert_eq!(s.downloaded, 3);
        assert!(root.join("klines/tiingo/SPY-1h.jsonl").exists());
        assert!(!root.join("klines/etoro").exists());

        let sourced = plain.clone().with_sourcing(BarSourcing {
            source: "tiingo".parse().unwrap(),
            day_cut: DayCut::NewYork17,
            series: [(
                venue.clone(),
                SourcedSeries {
                    from: from.clone(),
                    regular_hours: false,
                },
            )]
            .into(),
        });
        let bars = sourced.load_klines(&venue, Interval::H1, t0, t1).unwrap();
        assert_eq!(bars.len(), 3);
        assert!(bars.iter().all(|c| c.instrument == venue));
        assert_eq!(bars[1].open_time, Timestamp::from_millis(3_600_000));
        // Unsourced reads unchanged: the venue has nothing cached.
        assert!(plain.read_klines(&venue, Interval::H1).unwrap().is_empty());
        match sourced.load_klines(&venue, Interval::D1, t0, t1) {
            Err(DataError::Missing(p)) => {
                assert!(p.ends_with("klines/tiingo/SPY-1d.jsonl"), "{p:?}")
            }
            other => panic!("{other:?}"),
        }
    }

    /// A source answering for another series than asked is refused.
    #[tokio::test]
    async fn fetch_bars_refuses_bars_of_another_series() {
        struct Liar;
        #[async_trait]
        impl BarSource for Liar {
            async fn bars(
                &self,
                _: &Symbol,
                _: Interval,
                _: Timestamp,
                _: Timestamp,
            ) -> Result<Vec<Candle>, ExchangeError> {
                Ok(vec![candle(
                    &"tiingo:QQQ".parse().unwrap(),
                    0,
                    ["1", "1", "1", "1"],
                )])
            }
        }
        let root = temp_dir("liar");
        let dir = DataDir::new(&root);
        let id: InstrumentId = "tiingo:SPY".parse().unwrap();
        let e = fetch_bars(
            &Liar,
            &dir,
            &id,
            Interval::H1,
            Timestamp::from_millis(0),
            Timestamp::from_millis(3_600_000),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, DataError::Corrupt { .. }), "{e}");
        assert!(!root.join("klines/tiingo/SPY-1h.jsonl").exists());
    }

    /// A local HTTP server answering every request with `body`.
    async fn serve(body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut req = Vec::new();
                let mut buf = [0; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = tcp.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let res = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                tcp.write_all(res.as_bytes()).await.unwrap();
            }
        });
        format!("http://{addr}")
    }

    /// A venue that states a fee: `fetch` caches it beside the filters,
    /// replacing an older one; one that doesn't leaves no file.
    #[tokio::test]
    async fn fetch_caches_the_venues_fee() {
        struct Venue(Option<VenueFee>);
        #[async_trait]
        impl HistorySource for Venue {
            async fn instrument(&self, _: &Symbol) -> Result<Instrument, ExchangeError> {
                Ok(btcusdt())
            }
            async fn klines(
                &self,
                _: &Symbol,
                _: Interval,
                _: Timestamp,
                _: Timestamp,
            ) -> Result<Vec<Candle>, ExchangeError> {
                Ok(Vec::new())
            }
            async fn fee(&self, _: &Symbol) -> Result<Option<VenueFee>, ExchangeError> {
                Ok(self.0.clone())
            }
        }
        let dir = DataDir::new(temp_dir("fee"));
        let id = btcusdt().id.clone();
        let (t0, t1) = (Timestamp::from_millis(0), Timestamp::from_millis(3_600_000));
        fetch(&Venue(None), &dir, &id, Interval::H1, t0, t1)
            .await
            .unwrap();
        assert_eq!(dir.read_fee(&id).unwrap(), None);
        let fee = |maker| VenueFee {
            kind: FeeKind::Rate {
                maker,
                taker: rust_decimal_macros::dec!(0.0016),
            },
            source: "test".into(),
        };
        for maker in [
            rust_decimal_macros::dec!(0.001),
            rust_decimal_macros::dec!(0.0008),
        ] {
            fetch(&Venue(Some(fee(maker))), &dir, &id, Interval::H1, t0, t1)
                .await
                .unwrap();
            assert_eq!(dir.read_fee(&id).unwrap(), Some(fee(maker)));
        }
    }

    /// A venue whose history fails and whose stand-in serves hours
    /// `oldest..10` (not all it has), cut to the range asked.
    struct StandIn {
        oldest: i64,
    }
    #[async_trait]
    impl HistorySource for StandIn {
        async fn instrument(&self, _: &Symbol) -> Result<Instrument, ExchangeError> {
            Ok(btcusdt())
        }
        async fn klines(
            &self,
            _: &Symbol,
            _: Interval,
            _: Timestamp,
            _: Timestamp,
        ) -> Result<Vec<Candle>, ExchangeError> {
            Err(ExchangeError::Http("HTTP 503".into()))
        }
        async fn klines_or_fallback(
            &self,
            _: &Symbol,
            _: Interval,
            start: Timestamp,
            end: Timestamp,
        ) -> Result<Klines, ExchangeError> {
            let id = btcusdt().id.clone();
            Ok(Klines {
                candles: (self.oldest..10)
                    .map(|i| candle(&id, i, ["1", "1", "1", "1"]))
                    .filter(|c| start <= c.open_time && c.open_time < end)
                    .collect(),
                fallback: Some(Fallback {
                    source: "stand-in".into(),
                    oldest: Some(Timestamp::from_millis(self.oldest * 3_600_000)),
                    exhausted: false,
                }),
            })
        }
    }

    fn hours(dir: &DataDir) -> Vec<i64> {
        dir.read_klines(&btcusdt().id, Interval::H1)
            .unwrap()
            .iter()
            .map(|c| c.open_time.as_millis() / 3_600_000)
            .collect()
    }

    /// Empty cache: a stand-in reaching back to hour 6 of the 0..10 asked
    /// is kept, with a note that older bars wait. Asked again (history
    /// still down), nothing new: the same note for the head, and one for
    /// the (empty) tail the stand-in covers.
    #[tokio::test]
    async fn a_stand_in_fills_an_empty_cache_and_says_how_far() {
        let dir = DataDir::new(temp_dir("standin-empty"));
        let id = btcusdt().id.clone();
        let to = Timestamp::from_millis(10 * 3_600_000);
        let s = fetch(
            &StandIn { oldest: 6 },
            &dir,
            &id,
            Interval::H1,
            Timestamp::from_millis(0),
            to,
        )
        .await
        .unwrap();
        assert_eq!((s.downloaded, s.cached), (4, 4));
        assert_eq!(hours(&dir), vec![6, 7, 8, 9]);
        assert_eq!(s.notes.len(), 1);
        assert!(
            s.notes[0].contains("stand-in")
                && s.notes[0].contains("reaches back to 1970-01-01T06:00:00Z only"),
            "{:?}",
            s.notes
        );
        let again = fetch(
            &StandIn { oldest: 6 },
            &dir,
            &id,
            Interval::H1,
            Timestamp::from_millis(0),
            to,
        )
        .await
        .unwrap();
        assert_eq!((again.downloaded, again.cached), (0, 4));
        // Head (0..6: still short) and tail (after 9: covered).
        assert_eq!(again.notes.len(), 2, "{:?}", again.notes);
        assert!(again.notes[0].contains("reaches back to 1970-01-01T06:00:00Z only"));
        assert!(again.notes[1].contains("covers the whole range"));
    }

    /// Cache ends at hour 2: a stand-in starting at hour 6 would leave
    /// hours 3..5 missing for good → refused, cache untouched; one
    /// reaching back to hour 1 fills the tail.
    #[tokio::test]
    async fn a_stand_in_never_leaves_a_hole_after_the_cache() {
        let dir = DataDir::new(temp_dir("standin-hole"));
        let id = btcusdt().id.clone();
        let cs: Vec<Candle> = (0..3)
            .map(|i| candle(&id, i, ["1", "1", "1", "1"]))
            .collect();
        dir.write_klines(&id, Interval::H1, &cs).unwrap();
        let (from, to) = (
            Timestamp::from_millis(0),
            Timestamp::from_millis(10 * 3_600_000),
        );
        let err = fetch(&StandIn { oldest: 6 }, &dir, &id, Interval::H1, from, to)
            .await
            .unwrap_err();
        assert!(matches!(err, DataError::Hole(_)), "{err}");
        assert_eq!(hours(&dir), vec![0, 1, 2]);

        let s = fetch(&StandIn { oldest: 1 }, &dir, &id, Interval::H1, from, to)
            .await
            .unwrap();
        assert_eq!((s.downloaded, s.cached), (7, 10));
        assert_eq!(hours(&dir), (0..10).collect::<Vec<_>>());
        assert!(
            s.notes[0].contains("covers the whole range"),
            "{:?}",
            s.notes
        );
    }

    /// A venue whose history fails and whose stand-in serves exactly
    /// `hours` (ascending; hours absent = market closed), cut to the range.
    struct Sparse {
        hours: Vec<i64>,
    }
    #[async_trait]
    impl HistorySource for Sparse {
        async fn instrument(&self, _: &Symbol) -> Result<Instrument, ExchangeError> {
            Ok(btcusdt())
        }
        async fn klines(
            &self,
            _: &Symbol,
            _: Interval,
            _: Timestamp,
            _: Timestamp,
        ) -> Result<Vec<Candle>, ExchangeError> {
            Err(ExchangeError::Http("HTTP 503".into()))
        }
        async fn klines_or_fallback(
            &self,
            _: &Symbol,
            _: Interval,
            start: Timestamp,
            end: Timestamp,
        ) -> Result<Klines, ExchangeError> {
            let id = btcusdt().id.clone();
            Ok(Klines {
                candles: self
                    .hours
                    .iter()
                    .map(|&i| candle(&id, i, ["1", "1", "1", "1"]))
                    .filter(|c| start <= c.open_time && c.open_time < end)
                    .collect(),
                fallback: Some(Fallback {
                    source: "stand-in".into(),
                    oldest: self
                        .hours
                        .first()
                        .map(|&h| Timestamp::from_millis(h * 3_600_000)),
                    exhausted: false,
                }),
            })
        }
    }

    /// Cache ends at hour 2. A stand-in whose oldest bar is hour 3, the
    /// very next one, leaves nothing missing → kept. One reaching back to
    /// hour 2 that then skips 3 and 4 (market closed: the venue has no
    /// such bars) overlaps the cache → kept, the gap as the venue served
    /// it. One starting at hour 5 could hide bars 3 and 4 → refused.
    #[tokio::test]
    async fn a_stand_in_next_to_or_over_the_cache_is_no_hole() {
        let id = btcusdt().id.clone();
        let (from, to) = (
            Timestamp::from_millis(0),
            Timestamp::from_millis(10 * 3_600_000),
        );
        let cached = |name: &str| {
            let dir = DataDir::new(temp_dir(name));
            let cs: Vec<Candle> = (0..3)
                .map(|i| candle(&id, i, ["1", "1", "1", "1"]))
                .collect();
            dir.write_klines(&id, Interval::H1, &cs).unwrap();
            dir
        };

        let dir = cached("standin-next");
        let s = fetch(&StandIn { oldest: 3 }, &dir, &id, Interval::H1, from, to)
            .await
            .unwrap();
        assert_eq!((s.downloaded, s.cached), (7, 10));
        assert_eq!(hours(&dir), (0..10).collect::<Vec<_>>());
        assert!(
            s.notes[0].contains("covers the whole range"),
            "{:?}",
            s.notes
        );

        let dir = cached("standin-closed");
        let s = fetch(
            &Sparse {
                hours: vec![2, 5, 6],
            },
            &dir,
            &id,
            Interval::H1,
            from,
            to,
        )
        .await
        .unwrap();
        assert_eq!((s.downloaded, s.cached), (2, 5));
        assert_eq!(hours(&dir), vec![0, 1, 2, 5, 6]);

        let dir = cached("standin-missing");
        let err = fetch(
            &Sparse { hours: vec![5, 6] },
            &dir,
            &id,
            Interval::H1,
            from,
            to,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DataError::Hole(_)), "{err}");
        assert_eq!(hours(&dir), vec![0, 1, 2]);
    }

    /// An instrument file from before the price band existed is replaced
    /// by today's filters, even when no candle is missing.
    #[tokio::test]
    async fn fetch_rewrites_the_instrument_file() {
        const INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING",
          "baseAsset":"BTC","quoteAsset":"USDT","filters":[
            {"filterType":"PRICE_FILTER","minPrice":"0.01","maxPrice":"1000000","tickSize":"0.01"},
            {"filterType":"LOT_SIZE","minQty":"0.00001","maxQty":"9000","stepSize":"0.00001"},
            {"filterType":"NOTIONAL","minNotional":"5"},
            {"filterType":"PERCENT_PRICE_BY_SIDE","bidMultiplierUp":"1.2","bidMultiplierDown":"0.5",
             "askMultiplierUp":"2","askMultiplierDown":"0.8","avgPriceMins":5},
            {"filterType":"MAX_NUM_ORDERS","maxNumOrders":200}]}]}"#;
        let dir = DataDir::new(temp_dir("refetch"));
        let old = btcusdt();
        let id = old.id.clone();
        assert_eq!(old.price_band, None);
        dir.write_instrument(&old).unwrap();
        let cs: Vec<Candle> = (0..2)
            .map(|i| candle(&id, i, ["100", "101", "99", "100"]))
            .collect();
        dir.write_klines(&id, Interval::H1, &cs).unwrap();

        let client = PublicClient::new(serve(INFO).await);
        // [first open, last open]: every candle cached, none requested.
        let s = fetch(
            &client,
            &dir,
            &id,
            Interval::H1,
            cs[0].open_time,
            cs[1].open_time,
        )
        .await
        .unwrap();
        assert_eq!(
            s,
            FetchSummary {
                downloaded: 0,
                cached: 2,
                notes: Vec::new(),
            }
        );
        let now = dir.read_instrument(&id).unwrap();
        assert_eq!(now.price_band.map(|b| b.avg_minutes), Some(5));
        assert_eq!(now.max_open_orders, Some(200));
    }
}
