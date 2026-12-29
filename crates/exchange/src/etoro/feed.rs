//! eToro's market data as a feed, and [`EtoroProvider`].
//!
//! eToro has no public kline stream we can use without parsing its
//! WebSocket's undocumented interval choice, so the feed polls: once at
//! start, the last `warmup` closed bars per instrument as `Backfill`; then
//! `lag` after every interval boundary, the newest closed bars, each new
//! one as `Candle`, in (close time, id) order. Daily bars end at 17:00 New
//! York, not at a UTC day boundary (`market` module docs): they are polled
//! every hour, which 17:00 New York always falls on (21:00 or 22:00 UTC). A closed market just
//! produces no bar (a stock over the weekend): not a stall. A bar that
//! shows up after a newer one was already delivered can't be delivered
//! without time running backwards: dropped with a warning. A poll that
//! fails is retried each boundary; failing for longer than `max_outage`
//! stops the run, as Binance's feed does.

use super::VENUE;
use super::broker::{EtoroApi, EtoroBroker, reconcile};
use super::client::EtoroClient;
use super::market::EtoroQuote;
use crate::dividend_watch::{DividendSource, DividendWatch};
use crate::split_watch::SplitWatch;
use crate::{Books, Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::{
    AssetClass, Candle, Instrument, InstrumentId, Interval, MarketEvent, Symbol, Timestamp,
};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// After a boundary, how long eToro gets to publish the closed bar.
pub const LAG: Duration = Duration::from_secs(5);
/// Bars asked for per poll (a missed boundary is caught up).
const POLL_BARS: usize = 5;

/// See the module docs.
pub struct EtoroFeed {
    client: EtoroClient,
    ids: Vec<(InstrumentId, i64)>,
    interval: Interval,
    warmup: usize,
    max_outage: Duration,
    lag: Duration,
    last: HashMap<InstrumentId, Timestamp>,
    newest: Option<Timestamp>,
    queue: VecDeque<MarketEvent>,
    warmed: bool,
    failing_since: Option<Instant>,
    /// Failed polls in a row: the next is retried after [`retry_after`],
    /// not at the next boundary.
    failures: u32,
    streak: crate::streak::FailureStreak,
}

impl EtoroFeed {
    pub fn new(
        client: EtoroClient,
        ids: Vec<(InstrumentId, i64)>,
        interval: Interval,
        warmup: usize,
        max_outage: Duration,
    ) -> Self {
        Self {
            client,
            ids,
            interval,
            warmup,
            max_outage,
            lag: LAG,
            last: HashMap::new(),
            newest: None,
            queue: VecDeque::new(),
            warmed: false,
            failing_since: None,
            failures: 0,
            streak: crate::streak::FailureStreak::default(),
        }
    }

    /// Queues `bars` (any instruments) that are new, in order; `backfill`
    /// marks history.
    /// Queues the bars not yet delivered, in time order. A warm-up is all
    /// `Backfill`; otherwise only each instrument's newest new bar is a
    /// `Candle` (a decision) and older ones caught up after a gap (the
    /// computer slept, eToro was down) are `Backfill`: history, never a
    /// decision on a stale close. As the Binance feed treats a reconnect.
    fn take(&mut self, mut bars: Vec<Candle>, backfill: bool) {
        bars.sort_by(|a, b| (a.close_time, &a.instrument).cmp(&(b.close_time, &b.instrument)));
        let mut newest: HashMap<InstrumentId, Timestamp> = HashMap::new();
        for c in &bars {
            let t = newest.entry(c.instrument.clone()).or_insert(c.close_time);
            *t = (*t).max(c.close_time);
        }
        for c in bars {
            if self
                .last
                .get(&c.instrument)
                .is_some_and(|t| c.close_time <= *t)
            {
                continue;
            }
            if self.newest.is_some_and(|n| c.close_time < n) {
                tracing::warn!(instrument = %c.instrument, "eToro bar arrived after newer ones; dropped");
                self.last.insert(c.instrument.clone(), c.close_time);
                continue;
            }
            self.last.insert(c.instrument.clone(), c.close_time);
            self.newest = Some(c.close_time);
            let decision = !backfill && newest.get(&c.instrument) == Some(&c.close_time);
            self.queue.push_back(if decision {
                MarketEvent::Candle(c)
            } else {
                MarketEvent::Backfill(c)
            });
        }
    }

    async fn poll(&self, n: usize) -> Result<Vec<Candle>, ExchangeError> {
        let mut all = Vec::new();
        for (id, etoro_id) in &self.ids {
            all.extend(self.client.recent(*etoro_id, id, self.interval, n).await?);
        }
        Ok(all)
    }
}

/// How often (ms) to poll for bars of `interval`: once per bar, except
/// daily bars, which end at 17:00 New York (`market::closed_by`; 23 or
/// 25 hours apart across a clock change): every hour, so each is taken at
/// the first hour boundary past its end, as with any other interval.
fn poll_every(interval: Interval) -> i64 {
    match interval {
        Interval::D1 => Interval::H1.as_millis(),
        other => other.as_millis(),
    }
}

/// Longest single sleep while waiting for a boundary: the wall clock is
/// re-read at least this often.
const WAIT_STEP: Duration = Duration::from_secs(30);

/// When to poll after `now` (ms): `lag` past the next multiple of `bar`.
fn next_poll_at(now: i64, bar: i64, lag: Duration) -> i64 {
    (now.div_euclid(bar) + 1) * bar + i64::try_from(lag.as_millis()).unwrap_or(0)
}

/// First retry after a failed poll; doubled each failure up to
/// [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Wait before retry `failures` (≥ 1) of a failed poll: 5 s, 10 s, … 60 s.
fn retry_after(failures: u32) -> Duration {
    RETRY_FIRST
        .saturating_mul(1 << failures.saturating_sub(1).min(4))
        .min(RETRY_MAX)
}

/// When to poll after `now` (ms): after `failures` failed polls, the retry
/// or the next boundary, whichever is first (a failure must not cost a
/// whole bar: on daily bars that lost the day, and `max_outage` meant a
/// day); else the next boundary.
pub(crate) fn poll_target(now: i64, bar: i64, lag: Duration, failures: u32) -> i64 {
    let boundary = next_poll_at(now, bar, lag);
    if failures == 0 {
        return boundary;
    }
    let retry = now + i64::try_from(retry_after(failures).as_millis()).unwrap_or(i64::MAX);
    retry.min(boundary)
}

/// How long to sleep next while waiting for `target` (ms); `None` once due.
pub(crate) fn wait_step(now: i64, target: i64) -> Option<Duration> {
    let left = u64::try_from(target - now).ok().filter(|l| *l > 0)?;
    Some(Duration::from_millis(left).min(WAIT_STEP))
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[async_trait]
impl MarketData for EtoroFeed {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        loop {
            if let Some(e) = self.queue.pop_front() {
                return Ok(Some(e));
            }
            if !self.warmed {
                let bars = self.poll(self.warmup).await?;
                self.take(bars, true);
                self.warmed = true;
                continue;
            }
            // Wait for the next boundary by the wall clock, in short steps:
            // a timer for the whole wait counts only time the computer is
            // awake (macOS), so a laptop asleep overnight polled hours or
            // days late (2026-11-20: a daily run saw no bar for 14 h). After
            // a sleep this polls at once and catches up.
            let target = poll_target(now_ms(), poll_every(self.interval), self.lag, self.failures);
            while let Some(step) = wait_step(now_ms(), target) {
                tokio::time::sleep(step).await;
            }
            match self.poll(POLL_BARS).await {
                Ok(bars) => {
                    self.failing_since = None;
                    self.failures = 0;
                    if let Some(n) = self.streak.ok() {
                        tracing::info!(failures = n, "eToro market data back");
                    }
                    self.take(bars, false);
                }
                Err(e) => {
                    let since = *self.failing_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > self.max_outage {
                        return Err(ExchangeError::Feed(format!(
                            "eToro market data unavailable for over {:?}: {e}",
                            self.max_outage
                        )));
                    }
                    self.failures = self.failures.saturating_add(1);
                    if self.streak.fail() {
                        tracing::warn!(error = %e, "eToro poll failed; retrying");
                    } else {
                        tracing::debug!(error = %e, failures = self.failures, "eToro poll still failing");
                    }
                }
            }
        }
    }
}

/// How often [`MarketHours`] asks whether each market is open.
pub const STATUS_POLL: Duration = Duration::from_secs(60);

/// Where [`MarketHours`] reads tradability from.
#[async_trait]
pub trait TradableSource: Send + Sync {
    async fn tradable(&self, etoro_id: i64) -> Result<bool, ExchangeError>;
}

#[async_trait]
impl TradableSource for EtoroClient {
    async fn tradable(&self, etoro_id: i64) -> Result<bool, ExchangeError> {
        self.tradable_now(etoro_id).await
    }
}

/// A feed that also reports when each instrument's market opens and
/// closes, as `MarketEvent::MarketSession` (`open: false` while closed).
/// A closed market isn't a halt: eToro takes orders then and fills them at
/// the open ("WaitingForMarket", demo 2026-11-20), which is where a
/// backtest fills them too, so strategies keep deciding (a daily bar closes
/// after the US market does: refusing orders then meant a daily stock
/// strategy never traded live). Multi-coin strategies stop waiting for a
/// closed instrument's bars once they stop coming (a stock sleeps
/// overnight while crypto keeps going). Polled before the first event and every `every`;
/// changes only, the first poll reporting markets already closed; stamped
/// with the next market event's time and delivered before it. A failed
/// poll is a warning: the last known state stands.
pub struct MarketHours {
    inner: Box<dyn MarketData>,
    source: Box<dyn TradableSource>,
    ids: Vec<(InstrumentId, i64)>,
    every: Duration,
    last_poll: Option<Instant>,
    /// Instruments the events sent so far report closed.
    closed: std::collections::HashSet<InstrumentId>,
    queue: VecDeque<MarketEvent>,
    failing: std::collections::HashMap<InstrumentId, crate::streak::FailureStreak>,
}

impl MarketHours {
    pub fn new(
        inner: Box<dyn MarketData>,
        source: Box<dyn TradableSource>,
        ids: Vec<(InstrumentId, i64)>,
        every: Duration,
    ) -> Self {
        Self {
            inner,
            source,
            ids,
            every,
            last_poll: None,
            closed: std::collections::HashSet::new(),
            queue: VecDeque::new(),
            failing: std::collections::HashMap::new(),
        }
    }
}

#[async_trait]
impl MarketData for MarketHours {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        if let Some(e) = self.queue.pop_front() {
            return Ok(Some(e));
        }
        let Some(event) = self.inner.next().await? else {
            return Ok(None);
        };
        if self.last_poll.is_none_or(|t| t.elapsed() >= self.every) {
            self.last_poll = Some(Instant::now());
            for (id, etoro_id) in &self.ids {
                match self.source.tradable(*etoro_id).await {
                    Ok(open) => {
                        if let Some(n) = self.failing.entry(id.clone()).or_default().ok() {
                            tracing::info!(instrument = %id, failed_polls = n, "eToro market status available again");
                        }
                        let was_closed = self.closed.contains(id);
                        if open == was_closed {
                            if open {
                                self.closed.remove(id);
                                // The engine logs the session change at info.
                                tracing::debug!(instrument = %id, "eToro market open");
                            } else {
                                self.closed.insert(id.clone());
                                tracing::debug!(instrument = %id, "eToro market closed");
                            }
                            self.queue.push_back(MarketEvent::MarketSession {
                                instrument: id.clone(),
                                open,
                                ts: event.ts(),
                            });
                        }
                    }
                    Err(e) => {
                        if self.failing.entry(id.clone()).or_default().fail() {
                            tracing::warn!(instrument = %id, error = %e, "eToro market status unavailable; keeping the last known")
                        } else {
                            tracing::debug!(instrument = %id, error = %e, "eToro market status still unavailable")
                        }
                    }
                }
            }
        }
        if self.queue.is_empty() {
            return Ok(Some(event));
        }
        self.queue.push_back(event);
        Ok(self.queue.pop_front())
    }
}

/// How an eToro run connects.
#[derive(Clone, Debug)]
pub struct EtoroConfig {
    pub interval: Interval,
    pub warmup: usize,
    pub max_outage: Duration,
    /// The account holder declared a signed W-8BEN (`[etoro]
    /// w8ben_signed`): a real account may then trade instruments eToro
    /// flags `requiresW8Ben` (US stocks); without it they are refused at
    /// start. Demo accounts don't need it.
    pub w8ben_signed: bool,
    /// Known stock splits (any instrument; the universe's are used):
    /// delivered by the feed in time order ([`SplitWatch`]); a live
    /// account's books take each one at start and when it is delivered.
    pub splits: Vec<bot_core::Split>,
    /// Known cash dividends (any instrument; the universe's are used:
    /// the committed list, for ETFs): delivered by the feed in time order
    /// ([`DividendWatch`]) with those eToro lists for the universe's stocks
    /// (polled every [`DIVIDEND_POLL`]). Booked by the CFD paper broker;
    /// an account run's books don't take them yet.
    pub dividends: Vec<bot_core::Dividend>,
    /// Trade the universe as 1x stock CFDs on the account (`[etoro]
    /// cfd_fills = "venue"`): instruments re-classed
    /// [`AssetClass::Cfd`], a sell from flat opens a CFD short, longs stay
    /// real (eToro has no 1x CFD long).
    pub cfd: bool,
    /// `[limits] account_max` ([`crate::account_cap`]); `None`: unchecked.
    pub account_max: Option<crate::account_cap::AccountMax>,
}

/// The universe as eToro instruments with eToro's ids, in one batch:
/// another venue's id is unknown here; on a real account an instrument
/// eToro flags `requiresW8Ben` is refused unless `w8ben_signed`.
pub(crate) async fn resolve_universe(
    client: &EtoroClient,
    universe: &[InstrumentId],
    w8ben_signed: bool,
) -> Result<Vec<(Instrument, i64)>, ExchangeError> {
    if let Some(id) = universe.iter().find(|id| id.venue().as_str() != VENUE) {
        return Err(ExchangeError::UnknownInstrument(id.clone()));
    }
    let symbols: Vec<_> = universe.iter().map(|id| id.symbol().clone()).collect();
    let found = client.instruments(&symbols).await?;
    let mut out = Vec::with_capacity(found.len());
    for (id, e) in universe.iter().zip(found) {
        if e.requires_w8ben && !w8ben_signed && client.account() == super::Account::Real {
            return Err(ExchangeError::Credentials(format!(
                "{id}: eToro requires a signed W-8BEN to trade it; once it is on file, \
                 set [etoro] w8ben_signed = true"
            )));
        }
        out.push((e.instrument, e.etoro_id));
    }
    Ok(out)
}

/// The bars of `universe` ([`EtoroFeed`]) with the market's open and
/// close ([`MarketHours`]).
pub(crate) async fn market_feed(
    client: &EtoroClient,
    universe: &[InstrumentId],
    config: &EtoroConfig,
) -> Result<Box<dyn MarketData>, ExchangeError> {
    let mut ids = Vec::with_capacity(universe.len());
    for id in universe {
        let (etoro_id, _, _) = client.lookup(id.symbol()).await?;
        ids.push((id.clone(), etoro_id));
    }
    let feed = EtoroFeed::new(
        client.clone(),
        ids.clone(),
        config.interval,
        config.warmup,
        config.max_outage,
    );
    let hours = MarketHours::new(Box::new(feed), Box::new(client.clone()), ids, STATUS_POLL);
    let splits = SplitWatch::new(Box::new(hours), &config.splits, universe);
    let mut stocks: Vec<(Symbol, i64, Vec<InstrumentId>)> = Vec::new();
    for id in universe {
        let text = id.symbol().as_str();
        let base: Symbol = text
            .strip_suffix(".RTH")
            .unwrap_or(text)
            .parse()
            .map_err(|_| ExchangeError::UnknownInstrument(id.clone()))?;
        if let Some(s) = stocks.iter_mut().find(|s| s.0 == base) {
            s.2.push(id.clone());
            continue;
        }
        let (etoro_id, kind, _) = client.lookup(&base).await?;
        if kind == "Stocks" {
            stocks.push((base, etoro_id, vec![id.clone()]));
        }
    }
    Ok(Box::new(DividendWatch::new(
        Box::new(splits),
        &config.dividends,
        universe,
        Some(Box::new(EtoroDividends {
            client: client.clone(),
            stocks,
        })),
        DIVIDEND_POLL,
    )))
}

/// How often a run reads eToro's dividend lists: one search per stock.
/// eToro lists a dividend only once its ex-date has passed (PCAR's of
/// 2026-12-18 was missing the day before), so a run learns it late anyway.
pub const DIVIDEND_POLL: Duration = Duration::from_secs(3600);

/// eToro's own dividend lists for the universe's stocks (a `.RTH` twin
/// takes its stock's; ETFs and crypto: none, eToro lists none).
struct EtoroDividends {
    client: EtoroClient,
    /// (stock, its eToro id, the universe's ids of it).
    stocks: Vec<(Symbol, i64, Vec<InstrumentId>)>,
}

#[async_trait]
impl DividendSource for EtoroDividends {
    async fn dividends(&self) -> Result<Vec<bot_core::Dividend>, ExchangeError> {
        let mut out = Vec::new();
        for (base, etoro_id, ids) in &self.stocks {
            for row in self.client.dividends(base, *etoro_id).await? {
                for id in ids {
                    // Split-adjusted to today's scale: exact for one paid
                    // since the last split, i.e. every one a run delivers.
                    match bot_core::Dividend::new(bot_core::DividendSpec {
                        instrument: id.clone(),
                        per_unit: row.amount,
                        at: row.at,
                    }) {
                        Ok(d) => out.push(d),
                        Err(e) => tracing::debug!(%id, error = %e, "eToro dividend row skipped"),
                    }
                }
            }
        }
        Ok(out)
    }
}

/// eToro as a provider: [`EtoroFeed`] and [`EtoroBroker`] on one account.
pub struct EtoroProvider {
    client: EtoroClient,
    config: EtoroConfig,
    universe: Vec<InstrumentId>,
    books: Arc<dyn Books>,
    run_tag: String,
    /// The universe as eToro instruments, looked up once (one batch) and
    /// shared by the engine, the feed, the broker and the close-out.
    resolved: tokio::sync::OnceCell<Vec<(Instrument, i64)>>,
}

impl EtoroProvider {
    pub fn new(
        client: EtoroClient,
        config: EtoroConfig,
        universe: Vec<InstrumentId>,
        books: Arc<dyn Books>,
    ) -> Self {
        Self {
            client,
            config,
            universe,
            books,
            run_tag: crate::binance::run_tag(now_ms()),
            resolved: tokio::sync::OnceCell::new(),
        }
    }

    pub fn run_tag(&self) -> &str {
        &self.run_tag
    }

    async fn resolved(&self) -> Result<Vec<(Instrument, i64)>, ExchangeError> {
        self.resolved
            .get_or_try_init(|| async {
                let found =
                    resolve_universe(&self.client, &self.universe, self.config.w8ben_signed)
                        .await?;
                if !self.config.cfd {
                    return Ok(found);
                }
                found
                    .into_iter()
                    .map(|(i, id)| Ok((super::cfd_paper::as_cfd(&i)?, id)))
                    .collect()
            })
            .await
            .cloned()
    }

    /// The universe's live bid and ask now, in one rates request (market
    /// data pool, shared with the feed), each with our instrument id. For
    /// display (the API values positions between bars); never a decision.
    /// An instrument eToro has no price for is left out.
    pub async fn quotes(&self) -> Result<Vec<(InstrumentId, EtoroQuote)>, ExchangeError> {
        let resolved = self.resolved().await?;
        let ids: Vec<i64> = resolved.iter().map(|(_, id)| *id).collect();
        Ok(name_quotes(&resolved, self.client.quotes(&ids).await?))
    }

    /// Settles every order still in flight and records its fills; positions
    /// stay. Call it however a run ends.
    pub async fn close_out(&self) -> Result<usize, ExchangeError> {
        let instruments = self.resolved().await?;
        let api: &dyn EtoroApi = &self.client;
        Ok(reconcile(
            api,
            &instruments,
            &*self.books,
            Duration::from_secs(1),
            &self.config.splits,
        )
        .await?
        .len())
    }
}

/// Pairs eToro's quotes with our instrument ids by eToro id; a quote for an
/// id outside the universe is dropped.
fn name_quotes(
    resolved: &[(Instrument, i64)],
    quotes: Vec<EtoroQuote>,
) -> Vec<(InstrumentId, EtoroQuote)> {
    quotes
        .into_iter()
        .filter_map(|q| {
            resolved
                .iter()
                .find(|(_, id)| *id == q.etoro_id)
                .map(|(i, _)| (i.id.clone(), q))
        })
        .collect()
}

#[async_trait]
impl Provider for EtoroProvider {
    fn id(&self) -> &str {
        "etoro"
    }

    fn asset_classes(&self) -> &[AssetClass] {
        if self.config.cfd {
            &[AssetClass::Cfd]
        } else {
            &[AssetClass::Spot]
        }
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        market_feed(&self.client, &self.universe, &self.config).await
    }

    /// Reconciles the books with the account, then opens the broker.
    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
        let instruments = self.resolved().await?;
        let api: &dyn EtoroApi = &self.client;
        // Reconcile books the splits at or before now, after the fills
        // of orders that executed before them.
        let recovered = reconcile(
            api,
            &instruments,
            &*self.books,
            Duration::from_secs(1),
            &self.config.splits,
        )
        .await?;
        tracing::info!(fills_recovered = recovered.len(), "reconciled with eToro");
        // The private feed: exact close fees and take-profit outcomes.
        let stream =
            super::stream::EtoroStream::start(self.client.keys().clone(), self.client.account());
        let cap = match &self.config.account_max {
            Some(cfg) => {
                let universe: Vec<Instrument> =
                    instruments.iter().map(|(i, _)| i.clone()).collect();
                Some(crate::account_cap::AccountCap::configured(cfg, &universe).await?)
            }
            None => None,
        };
        let broker = EtoroBroker::open(
            Box::new(self.client.clone()),
            instruments,
            self.run_tag.clone(),
            self.books.clone(),
        )
        .await?
        .with_recovered(recovered)
        .with_stream(stream)
        .with_splits(self.config.splits.clone())
        .with_account_check();
        Ok(Box::new(match cap {
            Some(cap) => broker.with_account_cap(cap),
            None => broker,
        }))
    }

    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        let InstrumentQuery::Ids(ids) = query;
        // The universe is resolved once; anything outside it is looked up.
        let known = self.resolved().await?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if id.venue().as_str() != VENUE {
                return Err(ExchangeError::UnknownInstrument(id.clone()));
            }
            match known.iter().find(|(i, _)| i.id == *id) {
                Some((i, _)) => out.push(i.clone()),
                None => {
                    let i = self.client.instrument(id.symbol()).await?.instrument;
                    out.push(if self.config.cfd {
                        super::cfd_paper::as_cfd(&i)?
                    } else {
                        i
                    });
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::etoro::{Account, EtoroKeys};
    use bot_core::{CandleSpec, Notional, Price, Qty};
    use rust_decimal_macros::dec;

    fn bar(sym: &str, i: i64) -> Candle {
        let p = Price::new(dec!(100));
        Candle::new(CandleSpec {
            instrument: format!("etoro:{sym}").parse().unwrap(),
            interval: Interval::H1,
            open_time: Timestamp::from_millis(i * 3_600_000),
            close_time: Timestamp::from_millis(i * 3_600_000 + 3_599_999),
            open: p,
            high: p,
            low: p,
            close: p,
            volume: Qty::new(dec!(0)),
            quote_volume: Notional::ZERO,
        })
        .unwrap()
    }

    fn spot(sym: &str) -> Instrument {
        Instrument::new(bot_core::InstrumentSpec {
            id: format!("etoro:{sym}").parse().unwrap(),
            class: AssetClass::Spot,
            base: bot_core::Asset::new(sym).unwrap(),
            quote: bot_core::Asset::new("USD").unwrap(),
            tick_size: Price::new(dec!(0.00000001)),
            lot_size: Qty::new(dec!(0.000001)),
            min_qty: Qty::new(dec!(0.000001)),
            min_notional: Notional::new(dec!(10)),
            price_band: None,
            max_open_orders: None,
            max_open_stops: None,
        })
        .unwrap()
    }

    fn quote(etoro_id: i64, bid: rust_decimal::Decimal) -> EtoroQuote {
        EtoroQuote {
            etoro_id,
            bid,
            ask: bid + dec!(1),
            at: 5,
            realtime: true,
        }
    }

    /// Against eToro demo (read-only: instrument lookup + one rates
    /// request): SPY and BTC come back named, bid ≤ ask, priced.
    /// `cargo test -p exchange live_provider_quotes -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs eToro demo keys and network"]
    async fn live_provider_quotes() {
        let client = EtoroClient::new(
            super::super::REST_URL,
            EtoroKeys::from_env().unwrap(),
            Account::Demo,
            Duration::from_secs(10),
        );
        let books = Arc::new(storage::SqlStore::in_memory().await.unwrap());
        let provider = EtoroProvider::new(
            client,
            EtoroConfig {
                interval: Interval::D1,
                warmup: 1,
                max_outage: Duration::from_secs(600),
                w8ben_signed: false,
                splits: Vec::new(),
                dividends: Vec::new(),
                cfd: false,
                account_max: None,
            },
            vec!["etoro:SPY".parse().unwrap(), "etoro:BTC".parse().unwrap()],
            books,
        );
        let quotes = provider.quotes().await.unwrap();
        for (id, q) in &quotes {
            println!(
                "{id}: bid {} ask {} at {} realtime {}",
                q.bid, q.ask, q.at, q.realtime
            );
            assert!(q.bid.is_sign_positive() && q.bid <= q.ask, "{id}: {q:?}");
        }
        let mut ids: Vec<String> = quotes.iter().map(|(id, _)| id.to_string()).collect();
        ids.sort();
        assert_eq!(ids, ["etoro:BTC", "etoro:SPY"]);
    }

    /// Quotes take our id by eToro id, whatever order eToro answers in; a
    /// quote for an id we didn't ask about is dropped.
    #[test]
    fn quotes_are_named_by_etoro_id() {
        let resolved = vec![(spot("AAPL"), 1001), (spot("BTC"), 100000)];
        let named = name_quotes(
            &resolved,
            vec![
                quote(100000, dec!(90000)),
                quote(7, dec!(1)),
                quote(1001, dec!(250)),
            ],
        );
        let got: Vec<(String, rust_decimal::Decimal)> = named
            .iter()
            .map(|(id, q)| (id.to_string(), q.bid))
            .collect();
        assert_eq!(
            got,
            vec![
                ("etoro:BTC".to_owned(), dec!(90000)),
                ("etoro:AAPL".to_owned(), dec!(250))
            ]
        );
    }

    fn feed() -> EtoroFeed {
        EtoroFeed::new(
            EtoroClient::new(
                "http://unused",
                EtoroKeys::new("a", "b"),
                Account::Demo,
                Duration::from_secs(1),
            ),
            vec![],
            Interval::H1,
            10,
            Duration::from_secs(600),
        )
    }

    /// Daily bars end at 17:00 New York, an hour boundary in UTC: polled
    /// hourly, a bar ending 22:00 UTC is asked for 5 s after it.
    #[test]
    fn daily_bars_are_polled_every_hour() {
        assert_eq!(poll_every(Interval::D1), 3_600_000);
        assert_eq!(poll_every(Interval::H4), 4 * 3_600_000);
        // Mon 2026-12-21 21:59:00 UTC → 22:00:05.
        let now = 1_797_890_340_000;
        assert_eq!(
            poll_target(now, poll_every(Interval::D1), LAG, 0),
            1_797_890_405_000
        );
    }

    fn ts(e: &MarketEvent) -> (String, i64) {
        match e {
            MarketEvent::Candle(c) | MarketEvent::Backfill(c) => (
                c.instrument.symbol().to_string(),
                c.open_time.as_millis() / 3_600_000,
            ),
            _ => unreachable!(),
        }
    }

    /// Warm-up as backfill in time order across instruments; a re-poll
    /// repeats bars already sent (skipped); a bar older than one already
    /// delivered (AAPL 3 after BTC 4) is dropped; a closed market adds
    /// nothing.
    #[test]
    fn bars_are_delivered_once_in_time_order() {
        let mut f = feed();
        f.take(vec![bar("BTC", 2), bar("AAPL", 1), bar("BTC", 1)], true);
        assert!(matches!(f.queue[0], MarketEvent::Backfill(_)));
        f.take(vec![bar("BTC", 2), bar("BTC", 3), bar("BTC", 4)], false);
        f.take(vec![bar("AAPL", 3)], false);
        f.take(vec![], false);
        let got: Vec<(String, i64)> = f.queue.iter().map(ts).collect();
        let want: Vec<(String, i64)> =
            [("AAPL", 1), ("BTC", 1), ("BTC", 2), ("BTC", 3), ("BTC", 4)]
                .iter()
                .map(|(s, i)| ((*s).to_owned(), *i))
                .collect();
        assert_eq!(got, want);
        assert!(matches!(f.queue[4], MarketEvent::Candle(_)));
    }

    /// Three new daily bars caught up in one poll (the computer slept two
    /// days): the two older are history, only the newest per instrument is
    /// a decision.
    #[test]
    fn bars_caught_up_after_a_gap_are_history_but_the_newest() {
        let mut f = feed();
        f.take(vec![bar("BTC", 1), bar("AAPL", 1)], true);
        f.queue.clear();
        f.take(
            vec![bar("BTC", 2), bar("BTC", 3), bar("BTC", 4), bar("AAPL", 4)],
            false,
        );
        let kinds: Vec<(String, i64, bool)> = f
            .queue
            .iter()
            .map(|e| {
                let (s, i) = ts(e);
                (s, i, matches!(e, MarketEvent::Candle(_)))
            })
            .collect();
        let want: Vec<(String, i64, bool)> = [
            ("BTC", 2, false),
            ("BTC", 3, false),
            ("AAPL", 4, true),
            ("BTC", 4, true),
        ]
        .iter()
        .map(|(s, i, c)| ((*s).to_owned(), *i, *c))
        .collect();
        assert_eq!(kinds, want);
    }

    /// A failed poll on daily bars is retried within seconds (5, 10, …,
    /// 60 s), not at the next day's boundary; a retry never waits past
    /// the boundary itself.
    #[test]
    fn a_failed_poll_is_retried_before_the_next_bar() {
        const DAY: i64 = 86_400_000;
        let lag = Duration::from_secs(5);
        let failed_at = 3 * DAY + 5_000;
        assert_eq!(poll_target(failed_at, DAY, lag, 0), 4 * DAY + 5_000);
        assert_eq!(poll_target(failed_at, DAY, lag, 1), failed_at + 5_000);
        assert_eq!(poll_target(failed_at, DAY, lag, 2), failed_at + 10_000);
        assert_eq!(poll_target(failed_at, DAY, lag, 5), failed_at + 60_000);
        assert_eq!(poll_target(failed_at, DAY, lag, 40), failed_at + 60_000);
        let minute = 60_000;
        let late = 10 * minute + 30_000;
        assert_eq!(poll_target(late, minute, lag, 5), 11 * minute + 5_000);
    }

    /// Daily bars: at 20:01 the next poll is 00:00:05 the next day. Waiting
    /// sleeps at most 30 s at a time against the wall clock, and nothing once
    /// due; woken hours late (the computer slept), it polls at once.
    #[test]
    fn waits_follow_the_wall_clock_in_short_steps() {
        const DAY: i64 = 86_400_000;
        let now = 2 * DAY + 20 * 3_600_000 + 60_000;
        let target = next_poll_at(now, DAY, Duration::from_secs(5));
        assert_eq!(target, 3 * DAY + 5_000);
        assert_eq!(wait_step(now, target), Some(Duration::from_secs(30)));
        assert_eq!(
            wait_step(target - 2_000, target),
            Some(Duration::from_secs(2))
        );
        assert_eq!(wait_step(target, target), None);
        assert_eq!(
            wait_step(target + 9 * 3_600_000, target),
            None,
            "slept past it"
        );
    }

    struct Script(std::sync::Mutex<VecDeque<Result<bool, ExchangeError>>>);

    #[async_trait]
    impl TradableSource for Script {
        async fn tradable(&self, _: i64) -> Result<bool, ExchangeError> {
            self.0.lock().unwrap().pop_front().unwrap_or(Ok(true))
        }
    }

    struct Bars(VecDeque<MarketEvent>);

    #[async_trait]
    impl MarketData for Bars {
        async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
            Ok(self.0.pop_front())
        }
    }

    /// One instrument, polled at every event (`every` 0): closed (event
    /// sent before bar 1, stamped with its time), still closed (nothing),
    /// poll failure (last state kept, nothing), open (sent before bar 4).
    #[tokio::test]
    async fn market_hours_report_changes_only() {
        let id: InstrumentId = "etoro:BARC.L".parse().unwrap();
        let source = Script(std::sync::Mutex::new(VecDeque::from([
            Ok(false),
            Ok(false),
            Err(ExchangeError::Http("down".into())),
            Ok(true),
        ])));
        let bars = Bars(
            (1..=4)
                .map(|i| MarketEvent::Candle(bar("BARC.L", i)))
                .collect(),
        );
        let mut w = MarketHours::new(
            Box::new(bars),
            Box::new(source),
            vec![(id.clone(), 2013)],
            Duration::ZERO,
        );
        let mut out = Vec::new();
        while let Some(e) = w.next().await.unwrap() {
            out.push(match e {
                MarketEvent::MarketSession { open, ts, .. } => {
                    format!("status {open} @{}", ts.as_millis() / 3_600_000)
                }
                MarketEvent::Candle(c) => format!("bar {}", c.open_time.as_millis() / 3_600_000),
                _ => unreachable!(),
            });
        }
        assert_eq!(
            out,
            [
                "status false @1",
                "bar 1",
                "bar 2",
                "bar 3",
                "status true @4",
                "bar 4"
            ]
        );
    }
}
