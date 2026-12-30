use crate::EngineError;
use crate::metrics as m;
use crate::risk;
use bot_core::{
    Asset, Candle, CorpAction, Decimal, Fill, InstrumentId, MarketEvent, Notional, Order, OrderId,
    OrderKind, Position, Price, Side, Signal, Size, Split, Timestamp,
};
use exchange::{Broker, ExchangeError, InstrumentQuery, Provider, exposure};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use strategy::{Context, Params, Strategy, driver};

/// Run settings independent of venue and strategy. Build it with the
/// fields you set and `..Default::default()` for the rest, so a new
/// setting doesn't break every caller.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// The only instruments the run may trade.
    pub whitelist: Vec<InstrumentId>,
    /// Candles kept per instrument in the strategy's rolling history.
    pub history_len: usize,
    /// How long before a scheduled delisting (`MarketEvent::Delisting`) the
    /// engine itself cancels the strategy's orders on the instrument and
    /// sells the holding at market, whatever the strategy does. New buys
    /// are refused from the announcement on.
    pub delist_exit: Duration,
    /// Stop the strategy once the run's equity falls this far from its
    /// peak (see [`KillSwitch`]); `None`: never.
    pub kill_switch: Option<KillSwitch>,
    /// What regulatory filings (`MarketEvent::Filing`) make the engine
    /// refuse or close. Inert while no filing arrives.
    pub filings: FilingGate,
    /// What a broken quote peg (`MarketEvent::Depeg`) makes the engine
    /// refuse or close. Inert while no depeg arrives.
    pub depeg: DepegGate,
    /// The most this bot may hold, in the whitelist's (one) quote
    /// (`[limits] max_exposure`): Σ over the whitelist of
    /// |`Instrument::notional`(qty, last close)| (perps and CFDs by
    /// notional, either side) plus what working orders could add
    /// (`exchange::exposure`). A Submit that would add past it is refused
    /// (`risk::check_exposure`); reductions always pass. `None`: no
    /// budget. Same in a backtest.
    pub max_exposure: Option<Notional>,
    /// Budgets over correlated instruments (`[limits.groups.<name>]`),
    /// checked after [`Self::max_exposure`] on every Submit on one of a
    /// group's instruments: Σ over the group of what [`Self::max_exposure`]
    /// counts (holdings at the last close plus what working orders could
    /// add), gross across instruments, plus the order's addition ≤ the
    /// group's cap, else refused (`risk::check_group_exposure`). Every
    /// group holding the instrument is checked. Empty: none. Same in a
    /// backtest.
    pub exposure_groups: Vec<risk::ExposureGroup>,
    /// The most the run may lose in one UTC day (see [`DailyLoss`]);
    /// `None`: no limit.
    pub daily_loss: Option<DailyLoss>,
    /// Where today's daily-loss measurement stood when an earlier run on
    /// the same books stopped ([`Snapshot::daily_loss`], saved by the
    /// binary). Taken only if it is for the UTC day of the run's first
    /// candle; otherwise the day starts afresh. `None`: nothing saved.
    pub daily_resume: Option<DayMark>,
    /// Refuse orders that would open or add on an instrument whose newest
    /// bar is more than this many of its bars older than the event being
    /// decided on (`risk::is_stale`; no bar yet counts as stale); orders
    /// that reduce always pass. Event time, never the wall clock: a
    /// backtest refuses exactly what a live run does. What it catches is a
    /// decision on one event about an instrument whose bars stopped: a
    /// multi-coin strategy acting on a coin the feed no longer delivers
    /// (halted pair, dropped subscription, market closed), or any strategy
    /// acting on a non-bar event (an indicator, a funding payment) after
    /// its bars stopped. It doesn't see a bar that reached the bot late by
    /// the clock: that is the feed's stall check (`ws::stale_after`).
    /// `None`: off.
    pub stale_after_bars: Option<u32>,
}

/// The engine's response to an issuer's SEC 8-K filings, whatever the
/// strategy does. For `window` after a filing reporting item 1.03
/// (bankruptcy or receivership) became known, orders that would open or
/// add on the instrument are refused, as from a delisting announcement
/// (equity in a bankrupt issuer is usually cancelled or worth little; a
/// filing within the window that only confirms a plan counts as well). Item
/// 3.01 (listing notice) likewise when `listing_notice` is on. Orders that
/// reduce a position always go through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilingGate {
    /// Refuse opening orders after an item 1.03.
    pub bankruptcy: bool,
    /// Refuse opening orders after an item 3.01. Off by default: 3.01 is
    /// also filed for a voluntary move between exchanges (Walmart to
    /// Nasdaq, 2025-11-20), where it would cost the window's new entries
    /// on a healthy stock.
    pub listing_notice: bool,
    /// After an item 1.03 (within `window`) the engine also closes the
    /// position at market, as the delisting exit does.
    pub exit_on_bankruptcy: bool,
    /// How long after the filing became known the gate holds.
    pub window: Duration,
}

/// Default [`FilingGate::window`]: a year, about as long as a Chapter 11
/// case runs; an issuer that emerges files again (item 1.03 on the plan's
/// confirmation), which restarts it.
pub const DEFAULT_FILING_WINDOW: Duration = Duration::from_secs(365 * 86_400);

impl Default for FilingGate {
    fn default() -> Self {
        Self {
            bankruptcy: true,
            listing_notice: false,
            exit_on_bankruptcy: false,
            window: DEFAULT_FILING_WINDOW,
        }
    }
}

/// The engine's response to a quote asset losing its USD peg
/// (`MarketEvent::Depeg`), whatever the strategy does. While the peg is
/// broken a price quoted in the coin moves with the coin: a strategy
/// reading a rise of BTCUSDC as BTC's rise would buy on the quote's fall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepegGate {
    /// Refuse orders that would open or add on instruments quoted in a
    /// depegged asset.
    pub refuse: bool,
    /// Also close those positions at market while depegged. A spot sell
    /// is paid in the depegged coin itself: this flattens price exposure,
    /// it doesn't get out of the coin.
    pub exit: bool,
    /// With `exit`, a whitelisted pair whose base is another stablecoin
    /// quoted in the run's quote (`binance:USDCUSDT` in a USDT run): once
    /// the quote depegs and every other position quoted in it is closed
    /// (nothing working), the engine buys it at market with what the
    /// broker can spend in the quote ([`exchange::Broker::quote_cash`]),
    /// once per depeg: an ordinary buy of a whitelisted instrument, so
    /// one-quote rules hold. Not bought (a rejection recorded) when its
    /// base is depegged too, or the broker doesn't track quote cash (venue
    /// brokers). Held after the peg returns: converting back is the
    /// owner's call. The depeg exit never sells it. `None`: the quote
    /// stays where it is.
    pub exit_to: Option<InstrumentId>,
}

impl Default for DepegGate {
    fn default() -> Self {
        Self {
            refuse: true,
            exit: false,
            exit_to: None,
        }
    }
}

/// A drawdown limit for the whole run, enforced by the engine whatever the
/// strategy does.
///
/// Equity = `capital` + the run's P&L: realized (fees and funding
/// included) plus each open position at its last close
/// ([`Instrument::notional`](bot_core::Instrument::notional) − cost
/// basis), over the whitelist, in their (one) quote. The peak starts at
/// `capital`. When equity falls to `peak · (1 − max_drawdown)` or below at
/// a candle, the strategy is muted for good (no hooks, no signals); the
/// engine cancels every working order and closes every position at
/// market, reduce-only, retrying each event like the delisting exit, and
/// once all is flat and nothing works the run ends with
/// [`RunReport::killed`] set. Same in a backtest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KillSwitch {
    /// What the drawdown is measured against at the start (the money the
    /// strategy trades with).
    pub capital: Notional,
    /// Fraction of the peak (`0.25` = 25%), in (0, 1).
    pub max_drawdown: Decimal,
}

/// A loss limit per UTC day, enforced by the engine whatever the strategy
/// does. Not a stop: the strategy keeps running and hears each refusal
/// through `on_rejected`.
///
/// The run's P&L is measured as the kill switch measures it (realized,
/// fees and funding included, plus each whitelisted position at its last
/// close minus its cost basis), at every candle, before the strategy
/// decides on it. The day's baseline is the P&L at the last candle before
/// the UTC day began (the run's first candle when the run starts that
/// day, or a saved [`DayMark`] for the same day). Once the P&L is at or
/// below baseline − `limit` ([`risk::daily_loss_reached`]), orders that
/// would open or add are refused (`RiskRejection::DailyLoss`) until the
/// next UTC day; reduce-only orders, sales of a long and covers of a short
/// still go through. Orders already working keep working. With `flatten`
/// the engine also cancels every working order and closes every position,
/// as the kill switch does, once per tripped day. The day is UTC
/// (crypto's convention; a US stock's session falls inside one). Same in
/// a backtest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DailyLoss {
    /// The most the run may lose in a day, in the whitelist's (one) quote.
    /// An amount, not a fraction: the day's loss is a difference of two
    /// P&L figures, so no capital is needed to measure it.
    pub limit: Notional,
    /// Also close every position when the limit is reached.
    pub flatten: bool,
}

/// Where the daily loss limit stands ([`DailyLoss`]): the UTC day it
/// measures, the run's P&L when that day began, and whether the limit was
/// reached that day. Carried in every [`Snapshot`] so the binary can save
/// it with the books and hand it back as [`EngineConfig::daily_resume`]:
/// a restart in the middle of a day keeps the day's baseline (a fresh one
/// at the restart would forget the losses before it). Money as a string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DayMark {
    /// 00:00 UTC of the day measured.
    pub day: Timestamp,
    /// The run's P&L when the day began.
    pub baseline: Notional,
    /// The limit was reached this day: opening orders refused until it ends.
    pub tripped: bool,
}

/// 00:00 UTC of the day `ts` falls in.
fn utc_day(ts: Timestamp) -> Timestamp {
    const DAY: i64 = 86_400_000;
    Timestamp::from_millis(ts.as_millis().div_euclid(DAY) * DAY)
}

/// Default for [`EngineConfig::delist_exit`]: a day, enough for a few
/// tries if a sale is refused, well inside the notice Binance gives.
pub const DEFAULT_DELIST_EXIT: Duration = Duration::from_secs(24 * 3600);

impl Default for EngineConfig {
    /// No instruments; `history_len` 500 (the CLI's default);
    /// [`DEFAULT_DELIST_EXIT`].
    fn default() -> Self {
        Self {
            whitelist: Vec::new(),
            history_len: 500,
            delist_exit: DEFAULT_DELIST_EXIT,
            kill_switch: None,
            filings: FilingGate::default(),
            depeg: DepegGate::default(),
            max_exposure: None,
            exposure_groups: Vec::new(),
            daily_loss: None,
            daily_resume: None,
            stale_after_bars: None,
        }
    }
}

/// A signal that didn't reach the broker, and why. Rejections don't stop a
/// run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub at: Option<Timestamp>,
    pub signal: Signal,
    pub reason: String,
}

/// An order the broker accepted: what kind it was and who sent it, so a
/// fill can be told apart afterwards (a stop's fill from a market one, the
/// engine's own forced exit from the strategy's). Fills name their order
/// by id; a broker's own forced closes (paper liquidation `liq-N`) have
/// no entry here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub id: OrderId,
    pub kind: OrderKind,
    pub reduce_only: bool,
    /// Set for the engine's own exits (`close_instrument`): why it closed
    /// the position ("delisting exit", "kill switch", a guard's reason).
    /// `None`: the strategy's signal.
    pub exit: Option<String>,
}

/// What a run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunReport {
    pub events: u64,
    /// Every fill, in execution order.
    pub fills: Vec<Fill>,
    pub rejections: Vec<Rejection>,
    /// Final position per whitelisted instrument, in whitelist order.
    pub positions: Vec<Position>,
    /// Why the kill switch stopped the run, if it did ([`KillSwitch`]):
    /// everything was closed and the feed's remaining events weren't read.
    pub killed: Option<String>,
    /// Losses the venue absorbed at forced closes
    /// ([`exchange::Broker::forgiven`]): the report books them back.
    pub forgiven: Vec<exchange::Forgiven>,
    /// Every order the broker accepted, in submit order ([`Placed`]).
    pub placed: Vec<Placed>,
    /// Each stretch a quote asset of the whitelist spent off its peg, with
    /// the quote cash held then ([`DepegSpell`]), in order.
    pub depegs: Vec<DepegSpell>,
}

/// A stretch a quote asset of the whitelist spent off its USD peg
/// (`MarketEvent::Depeg`), and what the broker held in it: how much of
/// the run's money sat in the broken coin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepegSpell {
    pub asset: Asset,
    /// Time of the event that reported the depeg.
    pub from: Timestamp,
    /// Time of the event that reported the peg back; `None`: still off at
    /// the end of the run.
    pub to: Option<Timestamp>,
    /// [`exchange::QuoteCash::held`] after the depeg event's fills;
    /// `None` when the broker doesn't track cash (venue brokers).
    pub held_at_start: Option<Notional>,
    /// The same when the peg came back (or the run ended).
    pub held_at_end: Option<Notional>,
}

/// The run's exposure to one quote asset of the whitelist, after an
/// event (`Snapshot::quote_exposure`): what an API or dashboard shows as
/// "holding X USDT while USDT is depegged".
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct QuoteExposure {
    pub asset: Asset,
    /// Off its USD peg now (`MarketEvent::Depeg`).
    pub depegged: bool,
    /// Quote cash the broker holds in it ([`exchange::QuoteCash::held`]);
    /// `None` when it doesn't track cash (venue brokers: the account's
    /// balance isn't the bot's books).
    pub cash: Option<Notional>,
    /// Σ |notional| at the last close (else |cost basis|) of the
    /// positions quoted in it: what selling them would turn into the coin.
    pub quoted_positions: Notional,
}

/// What a live run looks like after one event: enough for a status page,
/// an API or metrics, without a handle on the broker or the strategy.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Snapshot {
    /// Time of the latest event (a candle's close time).
    pub at: Option<Timestamp>,
    pub events: u64,
    pub fills: usize,
    pub rejections: usize,
    /// Broker position per whitelisted instrument, in whitelist order.
    pub positions: Vec<Position>,
    /// The broker's working orders.
    pub open_orders: Vec<Order>,
    /// Latest closed candle per whitelisted instrument that has one.
    pub last_candles: Vec<Candle>,
    /// The strategy's [`Strategy::save_state`] after this event.
    pub strategy_state: Option<serde_json::Value>,
    /// [`Broker::fills_mark`] after this event: saved with
    /// `strategy_state`, so a restart hands the strategy the fills booked
    /// after it. Not serialized (books bookkeeping, not a view).
    #[serde(skip)]
    pub fills_mark: Option<i64>,
    /// Newest value the strategy knows of each market-wide series
    /// (`MarketEvent::Indicator`), ordered by series id; empty when the
    /// run receives none.
    pub indicators: Vec<bot_core::IndicatorValue>,
    /// Fills settled at this event, in settle order: for an observer that
    /// keeps its own record (a paper run's API books). Not serialized:
    /// `fills` counts them all.
    #[serde(skip)]
    pub new_fills: Vec<bot_core::Fill>,
    /// The daily loss limit's day after this event ([`DayMark`]); `None`
    /// while it is off or before the first candle. Not serialized: books
    /// bookkeeping, saved by the binary.
    #[serde(skip)]
    pub daily_loss: Option<DayMark>,
    /// Exposure to each quote asset of the whitelist ([`QuoteExposure`]),
    /// in whitelist order of first appearance.
    pub quote_exposure: Vec<QuoteExposure>,
}

/// Watches a run from outside. Called after every event has been fully
/// handled (settled, decided, routed); it must return quickly, since the
/// loop waits for it. It can't change the run.
pub trait Observer: Send {
    fn on_snapshot(&mut self, snapshot: &Snapshot);
}

/// Runs `strategy` against `provider` until the feed ends.
///
/// Each event goes through the same steps, in an order that is the core of
/// the no-lookahead guarantee (invariant 2):
/// 1. The feed must not go backwards in time.
/// 2. The broker settles pending orders against the event. Orders were
///    decided on earlier events, so they fill no earlier than this one.
/// 3. The context's open orders are refreshed from the broker. Each fill
///    updates the context's position and reaches `on_fill`,
///    before the event joins the history: a fill at a candle's open must
///    not see that candle's close.
/// 4. The event joins the history and reaches `on_event`.
/// 5. Signals from `on_fill` and `on_event` go through risk to the broker,
///    stamped with this event's time.
///
/// Before `on_start`, the context gets the broker's position for every
/// whitelisted instrument (flat in a backtest; a live broker's stored
/// holdings).
///
/// Backtest and live call this same function; only `provider` differs.
pub async fn run<P: Provider + ?Sized>(
    provider: &P,
    strategy: &mut dyn Strategy,
    params: Params,
    config: &EngineConfig,
) -> Result<RunReport, EngineError> {
    run_inner(provider, strategy, params, config, None, None).await
}

/// [`run`], handing `observer` a [`Snapshot`] after every event, and
/// restoring the strategy from `resume` (a previous run's
/// [`Snapshot::strategy_state`]) after `on_start`. A state the strategy
/// refuses is logged and the strategy runs fresh. The loop is otherwise
/// identical, so what is observed is exactly what [`run`] does.
pub async fn run_observed<P: Provider + ?Sized>(
    provider: &P,
    strategy: &mut dyn Strategy,
    params: Params,
    config: &EngineConfig,
    observer: &mut dyn Observer,
    resume: Option<serde_json::Value>,
) -> Result<RunReport, EngineError> {
    run_inner(provider, strategy, params, config, Some(observer), resume).await
}

async fn run_inner<P: Provider + ?Sized>(
    provider: &P,
    strategy: &mut dyn Strategy,
    params: Params,
    config: &EngineConfig,
    mut observer: Option<&mut dyn Observer>,
    resume: Option<serde_json::Value>,
) -> Result<RunReport, EngineError> {
    let instruments = provider
        .resolve(&InstrumentQuery::Ids(config.whitelist.clone()))
        .await?;
    if let Some(i) = instruments
        .iter()
        .find(|i| !provider.asset_classes().contains(&i.class))
    {
        return Err(EngineError::UnsupportedAssetClass(i.id.clone()));
    }
    let mut feed = provider.market_data().await?;
    let mut broker = provider.broker().await?;
    let mut ctx = driver::new(instruments, params, config.history_len);
    // A live broker may start from holdings an earlier run left; the
    // strategy must see them from `on_start` on.
    for id in &config.whitelist {
        driver::set_position(&mut ctx, broker.position(id));
    }
    let mut run = Run {
        broker: broker.as_mut(),
        next_order: 1,
        report: RunReport::default(),
        exit_cancelled: HashSet::new(),
        exit_sells: HashSet::new(),
        peak: config.kill_switch.map(|k| k.capital),
        killed: None,
        filings: config.filings,
        depeg: config.depeg.clone(),
        max_exposure: config.max_exposure,
        exposure_groups: config.exposure_groups.clone(),
        routed: Vec::new(),
        day: config.daily_loss.and(config.daily_resume),
        last_pnl: None,
        flattened: None,
        stale_after_bars: config.stale_after_bars,
        tracked: HashMap::new(),
        exit_into_done: false,
    };

    strategy.on_start(&mut ctx);
    if let Some(state) = resume {
        match strategy.restore_state(state, &ctx) {
            Ok(()) => tracing::info!("strategy state restored"),
            Err(e) => tracing::warn!(error = %e, "saved strategy state discarded; starting fresh"),
        }
    }
    check_fault(strategy)?;
    let signals = driver::take_signals(&mut ctx);
    run.route(&mut ctx, strategy, signals).await?;
    check_fault(strategy)?;
    // Fills made while the bot was down reach `on_fill` with the first
    // event the strategy decides on, once its history has warmed up (a
    // follow-up order may need a last close). Taken from the broker only
    // then, before that event's settle: its fills mark (`Broker::
    // fills_mark`) covers them from that settle on, not before.
    let mut recovered_pending = true;

    let mut last: Option<Timestamp> = None;
    // Splits seen so far: a bar that opened before one (a late backfill,
    // a bar straddling it) is put on the new scale before anyone sees it.
    let mut splits: HashMap<InstrumentId, Vec<Split>> = HashMap::new();
    while let Some(event) = feed.next().await? {
        let event = on_split_scale(event, &splits, &ctx);
        let ts = event.ts();
        if let Some(prev) = last.filter(|prev| ts < *prev) {
            return Err(EngineError::OutOfOrder {
                last: prev,
                got: ts,
            });
        }
        last = Some(ts);
        run.report.events += 1;
        metrics::counter!(m::EVENTS).increment(1);
        if let MarketEvent::Candle(c) | MarketEvent::Backfill(c) = &event {
            // Seconds as f64 for the exporter only; never read back.
            metrics::gauge!(m::LAST_CANDLE, "instrument" => c.instrument.to_string())
                .set(c.close_time.as_millis() as f64 / 1000.0);
        }

        let mut late = Vec::new();
        if recovered_pending && !matches!(event, MarketEvent::Backfill(_)) {
            recovered_pending = false;
            late = run.broker.take_recovered_fills();
        }
        let mut fills = run.broker.settle(&event).await?;
        let first_fill = run.report.fills.len();
        if !late.is_empty() {
            late.append(&mut fills);
            fills = late;
        }
        driver::set_open_orders(&mut ctx, run.broker.open_orders());
        driver::set_cancelling_orders(&mut ctx, run.broker.cancelling_orders());
        for fill in fills {
            metrics::counter!(
                m::FILLS,
                "instrument" => fill.instrument.to_string(),
                "side" => side_label(fill.side),
                "liquidity" => match fill.liquidity {
                    bot_core::Liquidity::Maker => "maker",
                    bot_core::Liquidity::Taker => "taker",
                },
            )
            .increment(1);
            tracing::info!(order = %run.broker.client_order_id(&fill.order_id), instrument = %fill.instrument, side = ?fill.side, "fill");
            run.measure_fill(&fill);
            driver::set_position(&mut ctx, run.broker.position(&fill.instrument));
            if run.killed.is_none() {
                strategy.on_fill(&mut ctx, &fill);
            }
            run.report.fills.push(fill);
        }
        run.forget_finished();

        if let MarketEvent::Delisting { instrument, at, .. } = &event {
            match at {
                Some(at) => {
                    tracing::warn!(%instrument, at = %at, "delisting scheduled: no new buys; holding sold before")
                }
                None => tracing::info!(%instrument, "delisting withdrawn"),
            }
            driver::set_delisting(&mut ctx, instrument.clone(), *at);
        }
        if let MarketEvent::Funding { instrument, .. } = &event {
            // Funding moved realized P&L without a fill.
            driver::set_position(&mut ctx, run.broker.position(instrument));
        }
        if let MarketEvent::CorporateAction(CorpAction::Dividend(d)) = &event {
            // So did a dividend (received, or paid by a short).
            driver::set_position(&mut ctx, run.broker.position(&d.instrument));
        }
        if let MarketEvent::CorporateAction(CorpAction::Split(split)) = &event {
            let id = &split.instrument;
            tracing::info!(instrument = %id, ratio = %split.ratio, "split: units and history rescaled, orders cancelled");
            // The broker multiplied the units in its settle.
            driver::set_position(&mut ctx, run.broker.position(id));
            run.cancel_for_split(id, ts).await?;
            driver::set_open_orders(&mut ctx, run.broker.open_orders());
            driver::set_cancelling_orders(&mut ctx, run.broker.cancelling_orders());
            driver::apply_split(&mut ctx, split);
            splits.entry(id.clone()).or_default().push(split.clone());
        }
        if let MarketEvent::TradingStatus {
            instrument,
            trading,
            ..
        } = &event
        {
            if *trading {
                tracing::info!(%instrument, "trading resumed");
            } else {
                tracing::warn!(%instrument, "trading halted: no orders until it resumes");
            }
            driver::set_trading(&mut ctx, instrument.clone(), *trading);
        }
        if let MarketEvent::MarketSession {
            instrument, open, ..
        } = &event
        {
            if *open {
                tracing::info!(%instrument, "market open");
            } else {
                tracing::info!(%instrument, "market closed: orders wait for the open");
            }
            driver::set_session(&mut ctx, instrument.clone(), *open);
        }
        if let MarketEvent::Indicator(v) = &event {
            driver::push_indicator(&mut ctx, v.clone());
        }
        if let MarketEvent::Filing(f) = &event {
            if f.has_item(bot_core::ITEM_BANKRUPTCY) || f.has_item(bot_core::ITEM_LISTING_NOTICE) {
                tracing::warn!(instrument = %f.instrument, form = %f.form, items = %f.items.join(","), accession = %f.accession, "filing: bankruptcy or listing notice");
            } else {
                tracing::debug!(instrument = %f.instrument, form = %f.form, items = %f.items.join(","), "filing");
            }
            driver::push_filing(&mut ctx, f.clone());
        }
        if let MarketEvent::Depeg {
            asset, depegged, ..
        } = &event
        {
            if *depegged {
                tracing::warn!(%asset, "quote asset depegged: no new positions quoted in it");
            } else {
                tracing::info!(%asset, "quote asset back on its peg");
            }
            driver::set_depegged(&mut ctx, asset.clone(), *depegged);
            if ctx.instruments().any(|i| i.quote == *asset) {
                run.depeg_spell(asset, *depegged, ts);
            }
        }
        driver::set_now(&mut ctx, ts);
        // A backfilled candle is history like any other; whether it is a
        // decision is the strategy's `on_event` (the default says no).
        if let MarketEvent::Candle(c) | MarketEvent::Backfill(c) = &event {
            driver::push_candle(&mut ctx, c.clone());
        }
        if let (Some(dl), MarketEvent::Candle(_)) = (config.daily_loss, &event) {
            run.measure_day(&ctx, config, dl, ts);
        }
        if run.killed.is_none() {
            let returned = strategy.on_event(&mut ctx, &event);
            // Covers this event's `on_fill` calls too: nothing they or
            // `on_event` queued is routed from a strategy that failed.
            check_fault(strategy)?;
            let mut signals = driver::take_signals(&mut ctx);
            signals.extend(returned);
            run.route(&mut ctx, strategy, signals).await?;
            check_fault(strategy)?;
        }
        run.exit_delisting(&ctx, config).await?;
        run.exit_guarded(&ctx, config).await?;
        if run.killed.is_none() {
            run.flatten_day(&ctx, config).await?;
        }
        if let (Some(ks), MarketEvent::Candle(_)) = (config.kill_switch, &event)
            && run.killed.is_none()
            && let Some(reason) = run.drawdown_breach(&ctx, config, ks)
        {
            tracing::error!(%reason, "kill switch: strategy stopped; closing every position");
            metrics::counter!(m::KILL_SWITCH).increment(1);
            run.killed = Some(reason);
        }
        // Ended by the kill switch: still observed (the last fills and the
        // state after them are saved), then the loop stops.
        let finished = run.killed.is_some() && run.close_everything(&ctx, config).await?;
        if finished {
            run.report.killed = run.killed.take();
        }

        if let Some(o) = observer.as_deref_mut() {
            o.on_snapshot(&Snapshot {
                at: Some(ts),
                events: run.report.events,
                fills: run.report.fills.len(),
                rejections: run.report.rejections.len(),
                positions: config
                    .whitelist
                    .iter()
                    .map(|id| run.broker.position(id))
                    .collect(),
                open_orders: run.broker.open_orders(),
                last_candles: config
                    .whitelist
                    .iter()
                    .filter_map(|id| ctx.last_candle(id).cloned())
                    .collect(),
                strategy_state: strategy.save_state(),
                fills_mark: run.broker.fills_mark(),
                indicators: ctx.latest_indicators().into_iter().cloned().collect(),
                new_fills: run.report.fills[first_fill..].to_vec(),
                daily_loss: run.day,
                quote_exposure: run.quote_exposure(&ctx),
            });
        }
        if finished {
            break;
        }
    }

    run.report.positions = config
        .whitelist
        .iter()
        .map(|id| run.broker.position(id))
        .collect();
    run.report.forgiven = run.broker.forgiven();
    for i in 0..run.report.depegs.len() {
        if run.report.depegs[i].to.is_none() {
            let held = run
                .broker
                .quote_cash(&run.report.depegs[i].asset)
                .map(|c| c.held);
            run.report.depegs[i].held_at_end = held;
        }
    }
    Ok(run.report)
}

/// `event` as the strategy and broker must see it after the `splits`
/// already applied: a candle that opened before one of its instrument's
/// splits (a backfilled bar older than the split, a bar straddling it) is
/// moved to the new scale ([`Split::adjust`], judged against the last
/// close in history, already on the new scale). Anything else as is.
fn on_split_scale(
    event: MarketEvent,
    splits: &HashMap<InstrumentId, Vec<Split>>,
    ctx: &Context,
) -> MarketEvent {
    let adjust = |c: Candle| {
        let Some(list) = splits.get(&c.instrument) else {
            return c;
        };
        let reference = ctx.last_candle(&c.instrument).map(|l| l.close);
        let open = c.open_time;
        list.iter()
            .filter(|s| open < s.at)
            .fold(c, |c, s| s.adjust(&c, reference))
    };
    match event {
        MarketEvent::Candle(c) => MarketEvent::Candle(adjust(c)),
        MarketEvent::Backfill(c) => MarketEvent::Backfill(adjust(c)),
        other => other,
    }
}

/// Stops the run if the strategy reported a fault (`Strategy::fault`).
fn check_fault(strategy: &dyn Strategy) -> Result<(), EngineError> {
    match strategy.fault() {
        Some(reason) => Err(EngineError::StrategyFault(reason)),
        None => Ok(()),
    }
}

struct Run<'a> {
    broker: &'a mut dyn Broker,
    next_order: u64,
    report: RunReport,
    /// Orders the delisting exit already asked to cancel.
    exit_cancelled: HashSet<OrderId>,
    /// The delisting exit's own closing orders: waited for, never cancelled.
    exit_sells: HashSet<OrderId>,
    /// Highest equity seen (kill switch on), from its `capital`.
    peak: Option<Notional>,
    /// Set when the kill switch trips: the strategy is muted from then on.
    killed: Option<String>,
    filings: FilingGate,
    depeg: DepegGate,
    max_exposure: Option<Notional>,
    exposure_groups: Vec<risk::ExposureGroup>,
    /// What each order accepted in the current routing pass may add
    /// (`exchange::exposure::added` when accepted), by instrument: the
    /// context's working orders are as of the event's settle, so a second
    /// buy in the same pass would not see the first one.
    routed: Vec<(InstrumentId, Notional)>,
    /// The daily loss limit's day (limit on), from the saved one if any.
    day: Option<DayMark>,
    /// The run's P&L at the last candle measured (limit on): the next
    /// day's baseline.
    last_pnl: Option<Notional>,
    /// The day the limit's flatten finished closing everything.
    flattened: Option<Timestamp>,
    stale_after_bars: Option<u32>,
    /// Accepted market and stop-market orders still working, with what
    /// their fills' slippage is measured against ([`Tracked`]).
    tracked: HashMap<OrderId, Tracked>,
    /// The depeg exit's buy of [`DepegGate::exit_to`] was tried in the
    /// current depeg (reset when the peg is back).
    exit_into_done: bool,
}

/// What an accepted market or stop-market order's fills are measured
/// against for [`m::FILL_SLIPPAGE`]. Metrics only: never read back into a
/// decision.
struct Tracked {
    venue: String,
    /// `market` or `stop`.
    kind: &'static str,
    reference: Price,
}

/// The price `order`'s fills are judged against, and the kind label: a
/// market order's last close at decision (`last_close`), a stop-market
/// order's stop. Other kinds (limits, stop-limits) can't fill worse than
/// their limit, so they aren't measured.
fn slippage_reference(order: &Order, last_close: Option<Price>) -> Option<(&'static str, Price)> {
    match order.kind {
        OrderKind::Market => last_close.map(|c| ("market", c)),
        OrderKind::StopMarket { stop } => Some(("stop", stop)),
        OrderKind::Limit { .. } | OrderKind::StopLimit { .. } => None,
    }
}

/// A fill at `price` against `reference`, in basis points, positive when
/// worse for the trader: a buy above the reference, a sell below it.
/// `None` for a reference that isn't positive or a result past Decimal's
/// range.
fn slippage_bps(side: Side, reference: Price, price: Price) -> Option<Decimal> {
    let r = reference.get();
    if r <= Decimal::ZERO {
        return None;
    }
    let bps = price
        .get()
        .checked_sub(r)?
        .checked_div(r)?
        .checked_mul(Decimal::from(10_000))?;
    Some(match side {
        Side::Buy => bps,
        Side::Sell => -bps,
    })
}

/// What the bot has at stake now (`exchange::exposure`): each whitelisted
/// position at its last close, plus what each working or cancelling order
/// (which may still fill) could add to it, counted in full (a partial fill
/// already in the position is counted twice: errs toward refusing). An
/// order that can't be valued fills the budget (refuse rather than guess).
fn bot_exposure(ctx: &Context) -> Notional {
    exposure_of(ctx, |_| true)
}

/// [`bot_exposure`] over the whitelisted instruments `keep` selects (a
/// correlated group's).
fn exposure_of(ctx: &Context, keep: impl Fn(&InstrumentId) -> bool) -> Notional {
    exposure::sum(ctx.instruments().filter(|i| keep(&i.id)).flat_map(|i| {
        let p = ctx.position(&i.id);
        let close = ctx.last_candle(&i.id).map(|c| c.close);
        let working = ctx
            .open_orders(&i.id)
            .chain(ctx.cancelling_orders(&i.id))
            .map(move |o| {
                exposure::added(i, p.qty(), o, close).unwrap_or(Notional::new(Decimal::MAX))
            });
        std::iter::once(exposure::held(i, &ctx.position(&i.id), close)).chain(working)
    }))
}

/// The per-bot budget (`risk::check_exposure`), then each correlated
/// group holding the order's instrument (`risk::check_group_exposure`, in
/// configured order: the first refusing group is named), on one order risk
/// built. The order's addition is `exchange::exposure::added`: an order
/// past the position it faces counts only what grows it on the other side
/// (a flip), as every exposure check does. `routed` = what orders accepted
/// earlier in the same routing pass may add ([`Run::routed`]): not yet
/// among the context's working orders, so counted here, or a strategy
/// sending several buys on one event (a rebalance) would pass each against
/// the budget alone.
fn within_budget(
    ctx: &Context,
    limit: Option<Notional>,
    groups: &[risk::ExposureGroup],
    routed: &[(InstrumentId, Notional)],
    order: Order,
) -> Result<Order, risk::RiskRejection> {
    let mut groups = groups
        .iter()
        .filter(|g| g.contains(&order.instrument))
        .peekable();
    if limit.is_none() && groups.peek().is_none() {
        return Ok(order);
    }
    let Some(i) = ctx.instrument(&order.instrument) else {
        return Err(risk::RiskRejection::NotInUniverse);
    };
    let close = ctx.last_candle(&i.id).map(|c| c.close);
    let adding = exchange::exposure::added(i, ctx.position(&i.id).qty(), &order, close)
        .map_err(|_| risk::RiskRejection::NoReferencePrice)?;
    if let Some(limit) = limit {
        let current =
            exposure::sum(std::iter::once(bot_exposure(ctx)).chain(routed.iter().map(|(_, n)| *n)));
        risk::check_exposure(limit, current, adding)?;
    }
    for g in groups {
        let current = exposure::sum(
            std::iter::once(exposure_of(ctx, |id| g.contains(id))).chain(
                routed
                    .iter()
                    .filter(|(id, _)| g.contains(id))
                    .map(|(_, n)| *n),
            ),
        );
        risk::check_group_exposure(g, current, adding)?;
    }
    Ok(order)
}

/// What `order`, just accepted, may add to the bot's exposure
/// (`exchange::exposure::added` on the position and last close it was
/// decided on; unvaluable = as much as can be, as [`bot_exposure`] counts
/// a working order).
fn routed_addition(ctx: &Context, order: &Order) -> Notional {
    let Some(i) = ctx.instrument(&order.instrument) else {
        return Notional::ZERO;
    };
    let close = ctx.last_candle(&i.id).map(|c| c.close);
    exposure::added(i, ctx.position(&i.id).qty(), order, close)
        .unwrap_or(Notional::new(Decimal::MAX))
}

/// Whether a filing reporting `item` on `id` became known within `window`
/// before now.
fn filed_within(ctx: &Context, id: &InstrumentId, item: &str, window: Duration) -> bool {
    let (Some(at), Some(now)) = (ctx.filed(id, item), ctx.now()) else {
        return false;
    };
    let window = i64::try_from(window.as_millis()).unwrap_or(i64::MAX);
    now.as_millis().saturating_sub(at.as_millis()) < window
}

/// Why the filing or depeg gate refuses an order that opens or adds on
/// `id` (metric code, reason), if one does.
fn guarded(
    ctx: &Context,
    filings: FilingGate,
    depeg: &DepegGate,
    id: &InstrumentId,
) -> Option<(&'static str, &'static str)> {
    if filings.bankruptcy && filed_within(ctx, id, bot_core::ITEM_BANKRUPTCY, filings.window) {
        return Some((
            "bankruptcy",
            "issuer filed for bankruptcy (8-K item 1.03): only orders that reduce the position",
        ));
    }
    if filings.listing_notice
        && filed_within(ctx, id, bot_core::ITEM_LISTING_NOTICE, filings.window)
    {
        return Some((
            "listing_notice",
            "issuer filed a listing notice (8-K item 3.01): only orders that reduce the position",
        ));
    }
    if depeg.refuse && ctx.quote_depegged(id) {
        return Some((
            "depeg",
            "quote asset is off its USD peg: only orders that reduce the position",
        ));
    }
    None
}

/// Whether the stale-data guard refuses opening orders on `id` now
/// (`EngineConfig::stale_after_bars`): its newest bar is older than the
/// limit at the current event's time.
fn stale(ctx: &Context, bars: Option<u32>, id: &InstrumentId) -> bool {
    let (Some(bars), Some(now)) = (bars, ctx.now()) else {
        return false;
    };
    match ctx.last_candle(id) {
        Some(c) => risk::is_stale(Some(c.close_time), c.interval, now, bars),
        None => true,
    }
}

/// Whether a `side` order of `size` (`kind`) on `id` could open or add to
/// a position rather than only reduce one: `exchange::exposure::opens_by`
/// (a buy unless it only covers a short; a sell unless it only reduces a
/// long, on an instrument that can be shorted; an order past the position
/// it faces flips it, so it opens). A quote budget is judged in base at
/// its limit, else the last close (the market reference risk sizes by);
/// without either, unknown: counts as opening. Shared by every guard that
/// refuses opening orders (delisting, filings, depeg, daily loss, stale).
fn opens(ctx: &Context, id: &InstrumentId, side: Side, size: Size, kind: OrderKind) -> bool {
    let held = ctx.position(id).qty();
    let Some(i) = ctx.instrument(id) else {
        // Outside the universe (refused later anyway): the old reading.
        return side == Side::Buy && !held.is_negative();
    };
    let own = match kind {
        OrderKind::Limit { price, .. } | OrderKind::StopLimit { limit: price, .. } => Some(price),
        OrderKind::StopMarket { stop } => Some(stop),
        OrderKind::Market => None,
    };
    let price = own.or_else(|| ctx.last_candle(id).map(|c| c.close));
    exposure::opens_by(i, held, side, exposure::base_qty(i, size, price))
}

impl Run<'_> {
    /// Records an order the broker accepted after `started`
    /// ([`m::ORDER_ACK`]), and remembers a market or stop-market one for
    /// its fills' slippage ([`m::FILL_SLIPPAGE`]).
    fn accepted(&mut self, order: &Order, started: std::time::Instant, last_close: Option<Price>) {
        let venue = order.instrument.venue().to_string();
        metrics::histogram!(m::ORDER_ACK, "venue" => venue.clone())
            .record(started.elapsed().as_secs_f64());
        if let Some((kind, reference)) = slippage_reference(order, last_close) {
            self.tracked.insert(
                order.id.clone(),
                Tracked {
                    venue,
                    kind,
                    reference,
                },
            );
        }
    }

    /// Records `fill`'s slippage when its order is tracked.
    fn measure_fill(&self, fill: &Fill) {
        let Some(t) = self.tracked.get(&fill.order_id) else {
            return;
        };
        if let Some(bps) = slippage_bps(fill.side, t.reference, fill.price) {
            use rust_decimal::prelude::ToPrimitive;
            // f64 for the exporter only; never read back.
            metrics::histogram!(
                m::FILL_SLIPPAGE,
                "venue" => t.venue.clone(),
                "side" => side_label(fill.side),
                "kind" => t.kind,
            )
            .record(bps.to_f64().unwrap_or(f64::NAN));
        }
    }

    /// Drops tracked orders no longer working or being cancelled: their
    /// fills have all been reported (a broker lets an order go only once
    /// they are).
    fn forget_finished(&mut self) {
        if self.tracked.is_empty() {
            return;
        }
        let live: HashSet<OrderId> = self
            .broker
            .open_orders()
            .into_iter()
            .chain(self.broker.cancelling_orders())
            .map(|o| o.id.clone())
            .collect();
        self.tracked.retain(|id, _| live.contains(id));
    }

    /// Deterministic ids, so two runs over the same data produce identical
    /// orders.
    fn mint_id(&mut self) -> OrderId {
        let id = OrderId::new(format!("o-{}", self.next_order));
        self.next_order += 1;
        // "o-" plus a u64 is at most 22 chars of [a-z0-9-]: always valid.
        id.unwrap_or_else(|_| unreachable!("generated order id is valid"))
    }

    /// The engine's own exit from instruments being delisted: while `now`
    /// is within `config.delist_exit` before an instrument's delisting, cancel
    /// every order on it still working (once each), and when none is
    /// working or being cancelled, close the lot-rounded position at market
    /// (sell a long, buy back a short) if the venue would take it (dust
    /// stays). Runs after the strategy's
    /// signals on every event, so it retries until flat; the strategy
    /// hears the fills like any other, but these orders aren't its signals
    /// (no `on_order` / `on_rejected`). A refusal is recorded in the
    /// report and logged; other broker errors stop the run, as for any
    /// order.
    async fn exit_delisting(
        &mut self,
        ctx: &Context,
        config: &EngineConfig,
    ) -> Result<(), EngineError> {
        let Some(now) = ctx.now() else {
            return Ok(());
        };
        let lead = i64::try_from(config.delist_exit.as_millis()).unwrap_or(i64::MAX);
        for id in &config.whitelist {
            let Some(at) = ctx.delisting(id) else {
                continue;
            };
            // The window ends at the delisting: after it the venue refuses
            // every order, and what's left stays where it is.
            if now.as_millis() < at.as_millis().saturating_sub(lead) || now >= at {
                continue;
            }
            self.close_instrument(ctx, id, now, "delisting exit")
                .await?;
        }
        Ok(())
    }

    /// The engine's exits for the filing and depeg gates, when configured:
    /// an instrument whose issuer filed for bankruptcy within the window
    /// (`FilingGate::exit_on_bankruptcy`), or quoted in a depegged asset
    /// (`DepegGate::exit`), is closed as the delisting exit closes one,
    /// retried each event until flat.
    async fn exit_guarded(
        &mut self,
        ctx: &Context,
        config: &EngineConfig,
    ) -> Result<(), EngineError> {
        let Some(now) = ctx.now() else {
            return Ok(());
        };
        let exit_to = self.depeg.exit_to.clone();
        // Some position in a depegged quote not closed yet: the buy of
        // `exit_to` waits for its proceeds.
        let mut closing = false;
        for id in &config.whitelist {
            let depeg_exit =
                self.depeg.exit && ctx.quote_depegged(id) && exit_to.as_ref() != Some(id);
            let why = if self.filings.exit_on_bankruptcy
                && filed_within(ctx, id, bot_core::ITEM_BANKRUPTCY, self.filings.window)
            {
                "bankruptcy exit"
            } else if depeg_exit {
                "depeg exit"
            } else {
                continue;
            };
            let done = self.close_instrument(ctx, id, now, why).await?;
            closing |= !done && depeg_exit;
        }
        let quote = exit_to
            .as_ref()
            .and_then(|id| ctx.instrument(id))
            .map(|i| i.quote.clone());
        if let (Some(to), Some(quote)) = (exit_to, quote)
            && self.depeg.exit
        {
            if !ctx.depegged(&quote) {
                self.exit_into_done = false;
            } else if !closing && !self.exit_into_done {
                self.exit_into(ctx, &to, now).await?;
            }
        }
        Ok(())
    }

    /// The depeg exit's way out of the run's quote ([`DepegGate::exit_to`]):
    /// a market buy of `to` for all the broker can spend in its quote,
    /// tried once per depeg once it has a last close and nothing is
    /// working on it. Engine-own, like the other exits (no `on_order` /
    /// `on_rejected`); a refusal is recorded in the report.
    async fn exit_into(
        &mut self,
        ctx: &Context,
        to: &InstrumentId,
        now: Timestamp,
    ) -> Result<(), EngineError> {
        const WHY: &str = "depeg exit";
        let (Some(inst), Some(last)) = (ctx.instrument(to), ctx.last_candle(to)) else {
            return Ok(()); // no price to send a market order against yet
        };
        if ctx.halted(to)
            || self
                .broker
                .open_orders()
                .iter()
                .chain(&self.broker.cancelling_orders())
                .any(|o| o.instrument == *to)
        {
            return Ok(());
        }
        self.exit_into_done = true;
        let spendable = self.broker.quote_cash(&inst.quote).map(|c| c.spendable);
        let signal = Signal::Submit {
            instrument: to.clone(),
            side: Side::Buy,
            size: Size::Quote(spendable.unwrap_or(Notional::ZERO)),
            kind: OrderKind::Market,
        };
        if ctx.depegged(&inst.base) {
            let reason = format!("{WHY}: {} is off its peg too: not bought", inst.base);
            self.reject(now, signal, reason);
            return Ok(());
        }
        let Some(budget) = spendable else {
            let reason = format!(
                "{WHY}: this broker doesn't track {} cash, so the buy of {to} can't be sized",
                inst.quote
            );
            self.reject(now, signal, reason);
            return Ok(());
        };
        if !budget.is_positive() {
            return Ok(()); // nothing left in the coin
        }
        let market = risk::MarketPrices {
            last_close: Some(last.close),
            average: None,
        };
        let oid = self.mint_id();
        let outcome = match risk::to_order(
            oid,
            Some(inst),
            Side::Buy,
            Size::Quote(budget),
            OrderKind::Market,
            market,
            now,
        ) {
            Ok(order) => {
                let started = std::time::Instant::now();
                match self.broker.submit(order.clone()).await {
                    Ok(_) => {
                        self.accepted(&order, started, Some(last.close));
                        tracing::warn!(order = %self.broker.client_order_id(&order.id), instrument = %to, "depeg exit: buying another stablecoin with the quote");
                        tracing::debug!(instrument = %to, budget = %budget.get(), "depeg exit buy");
                        self.report.placed.push(Placed {
                            id: order.id.clone(),
                            kind: OrderKind::Market,
                            reduce_only: false,
                            exit: Some(WHY.to_owned()),
                        });
                        Ok(())
                    }
                    Err(e) => Err(refusal(e)?),
                }
            }
            Err(r) => Err(r.to_string()),
        };
        if let Err(reason) = outcome {
            self.reject(now, signal, format!("{WHY}: {reason}"));
        }
        Ok(())
    }

    /// Opens or closes a [`DepegSpell`] of `asset` at a depeg event.
    fn depeg_spell(&mut self, asset: &Asset, depegged: bool, ts: Timestamp) {
        let held = self.broker.quote_cash(asset).map(|c| c.held);
        let open = self
            .report
            .depegs
            .iter_mut()
            .rev()
            .find(|s| s.asset == *asset && s.to.is_none());
        match (open, depegged) {
            (None, true) => self.report.depegs.push(DepegSpell {
                asset: asset.clone(),
                from: ts,
                to: None,
                held_at_start: held,
                held_at_end: None,
            }),
            (Some(spell), false) => {
                spell.to = Some(ts);
                spell.held_at_end = held;
            }
            _ => {}
        }
    }

    /// [`QuoteExposure`] per quote asset of the whitelist.
    fn quote_exposure(&self, ctx: &Context) -> Vec<QuoteExposure> {
        let mut quotes: Vec<&Asset> = Vec::new();
        for i in ctx.instruments() {
            if !quotes.contains(&&i.quote) {
                quotes.push(&i.quote);
            }
        }
        quotes
            .into_iter()
            .map(|q| QuoteExposure {
                asset: q.clone(),
                depegged: ctx.depegged(q),
                cash: self.broker.quote_cash(q).map(|c| c.held),
                quoted_positions: exchange::exposure::sum(
                    ctx.instruments().filter(|i| i.quote == *q).map(|i| {
                        let close = ctx.last_candle(&i.id).map(|c| c.close);
                        exchange::exposure::held(i, &self.broker.position(&i.id), close)
                    }),
                ),
            })
            .collect()
    }

    /// The run's equity for the kill switch (see [`KillSwitch`]); a reason
    /// when it is at or below `peak · (1 − max_drawdown)`, after raising
    /// the peak.
    fn drawdown_breach(
        &mut self,
        ctx: &Context,
        config: &EngineConfig,
        ks: KillSwitch,
    ) -> Option<String> {
        let equity = ks.capital + self.pnl(ctx, config);
        let peak = self.peak.unwrap_or(ks.capital).max(equity);
        self.peak = Some(peak);
        let floor = peak.get() * (Decimal::ONE - ks.max_drawdown);
        (equity.get() <= floor).then(|| {
            format!(
                "equity {} fell to or below {}% under its peak {}",
                equity.get().round_dp(8),
                (ks.max_drawdown * Decimal::ONE_HUNDRED).normalize(),
                peak.get().round_dp(8)
            )
        })
    }

    /// The run's P&L, for the kill switch and the daily loss limit:
    /// realized (fees and funding included) plus each whitelisted position
    /// at its last close
    /// ([`Instrument::notional`](bot_core::Instrument::notional) − cost
    /// basis; none yet → 0), in the whitelist's (one) quote.
    fn pnl(&self, ctx: &Context, config: &EngineConfig) -> Notional {
        config
            .whitelist
            .iter()
            .map(|id| {
                let p = self.broker.position(id);
                let open = match (ctx.instrument(id), ctx.last_candle(id)) {
                    (Some(inst), Some(c)) => inst.notional(p.qty(), c.close) - p.cost_basis(),
                    _ => Notional::ZERO,
                };
                p.realized_pnl() + open
            })
            .sum()
    }

    /// The daily loss limit at a candle stamped `ts` (see [`DailyLoss`]):
    /// a new UTC day starts from the P&L at the last candle measured (the
    /// run's first candle: its own P&L), then the limit is tested.
    fn measure_day(&mut self, ctx: &Context, config: &EngineConfig, dl: DailyLoss, ts: Timestamp) {
        let pnl = self.pnl(ctx, config);
        let today = utc_day(ts);
        let mut mark = match self.day {
            Some(m) if m.day == today => m,
            _ => DayMark {
                day: today,
                baseline: self.last_pnl.unwrap_or(pnl),
                tripped: false,
            },
        };
        self.last_pnl = Some(pnl);
        if !mark.tripped && risk::daily_loss_reached(mark.baseline, pnl, dl.limit) {
            mark.tripped = true;
            tracing::warn!(
                flatten = dl.flatten,
                "daily loss limit reached: no new positions until the next UTC day"
            );
            tracing::debug!(baseline = %mark.baseline.get(), pnl = %pnl.get(), limit = %dl.limit.get(), "daily loss");
            metrics::counter!(m::DAILY_LOSS).increment(1);
        }
        self.day = Some(mark);
    }

    /// Whether the daily loss limit refuses opening orders now: reached on
    /// the UTC day `ctx.now()` falls in.
    fn day_tripped(&self, ctx: &Context) -> bool {
        match (self.day, ctx.now()) {
            (Some(m), Some(now)) => m.tripped && m.day == utc_day(now),
            _ => false,
        }
    }

    /// The daily loss limit's flatten ([`DailyLoss::flatten`]): on a
    /// tripped day, every whitelisted instrument closed as the kill switch
    /// closes them, retried each event until all are flat with nothing
    /// working; then left alone for the rest of the day.
    async fn flatten_day(
        &mut self,
        ctx: &Context,
        config: &EngineConfig,
    ) -> Result<(), EngineError> {
        let (Some(dl), Some(now)) = (config.daily_loss, ctx.now()) else {
            return Ok(());
        };
        let today = utc_day(now);
        if !dl.flatten || !self.day_tripped(ctx) || self.flattened == Some(today) {
            return Ok(());
        }
        let mut done = true;
        for id in &config.whitelist {
            done &= self.close_instrument(ctx, id, now, "daily loss").await?;
        }
        if done {
            self.flattened = Some(today);
        }
        Ok(())
    }

    /// The kill switch's exit: every whitelisted instrument closed as the
    /// delisting exit closes one. True once all are flat (or dust) with
    /// nothing working or being cancelled.
    async fn close_everything(
        &mut self,
        ctx: &Context,
        config: &EngineConfig,
    ) -> Result<bool, EngineError> {
        let Some(now) = ctx.now() else {
            return Ok(false);
        };
        let mut done = true;
        for id in &config.whitelist {
            done &= self.close_instrument(ctx, id, now, "kill switch").await?;
        }
        Ok(done)
    }

    /// Closes `id` for an engine exit (`why` names it in logs and
    /// rejections): cancel every working order on it (once each), and
    /// when none is working or being cancelled, close the lot-rounded
    /// position at market, reduce-only (sell a long, buy back a short), if
    /// the venue would take it (dust stays). The strategy hears the fills
    /// like any other, but these orders aren't its signals (no `on_order` /
    /// `on_rejected`). A refusal is recorded in the report and logged;
    /// other broker errors stop the run, as for any order. True when
    /// nothing is left to do: flat or dust, nothing working.
    async fn close_instrument(
        &mut self,
        ctx: &Context,
        id: &InstrumentId,
        now: Timestamp,
        why: &str,
    ) -> Result<bool, EngineError> {
        if ctx.halted(id) {
            return Ok(false); // nothing can be done until it resumes
        }
        let working: Vec<OrderId> = self
            .broker
            .open_orders()
            .into_iter()
            .filter(|o| o.instrument == *id)
            .map(|o| o.id.clone())
            .collect();
        if working.iter().any(|o| self.exit_sells.contains(o)) {
            return Ok(false); // our sell is working: wait for it
        }
        for oid in &working {
            if !self.exit_cancelled.insert(oid.clone()) {
                continue;
            }
            tracing::warn!(order = %self.broker.client_order_id(oid), instrument = %id, "engine exit: cancelling order");
            if let Err(e) = self.broker.cancel(oid.clone()).await {
                let reason = format!("{why}: {}", refusal(e)?);
                self.reject(now, Signal::Cancel(oid.clone()), reason);
            }
        }
        let cancelling = self
            .broker
            .cancelling_orders()
            .iter()
            .any(|o| o.instrument == *id);
        if !working.is_empty() || cancelling {
            return Ok(false); // sell once nothing else can fill
        }
        let (Some(inst), Some(last)) = (ctx.instrument(id), ctx.last_candle(id)) else {
            return Ok(false);
        };
        let held = self.broker.position(id).qty();
        let side = if held.is_negative() {
            Side::Buy
        } else {
            Side::Sell
        };
        let units = inst.round_qty(held.abs());
        if inst.check_market(units, last.close, side).is_err() {
            return Ok(true); // flat, or dust the venue won't take
        }
        // Reduce-only: the exit closes, it never opens or flips.
        let signal = Signal::Reduce {
            instrument: id.clone(),
            side,
            qty: units,
            kind: OrderKind::Market,
        };
        let oid = self.mint_id();
        let market = risk::MarketPrices {
            last_close: Some(last.close),
            average: None,
        };
        let outcome = match risk::to_order(
            oid,
            Some(inst),
            side,
            Size::Base(units),
            OrderKind::Market,
            market,
            now,
        )
        .and_then(|o| o.with_reduce_only().map_err(risk::RiskRejection::Invalid))
        {
            Ok(order) => {
                let oid = order.id.clone();
                let started = std::time::Instant::now();
                match self.broker.submit(order.clone()).await {
                    Ok(_) => {
                        self.accepted(&order, started, Some(last.close));
                        tracing::warn!(order = %self.broker.client_order_id(&oid), instrument = %id, side = ?side, "engine exit: closing the position");
                        self.report.placed.push(Placed {
                            id: oid.clone(),
                            kind: OrderKind::Market,
                            reduce_only: true,
                            exit: Some(why.to_owned()),
                        });
                        self.exit_sells.insert(oid);
                        Ok(())
                    }
                    Err(e) => Err(refusal(e)?),
                }
            }
            Err(r) => Err(r.to_string()),
        };
        if let Err(reason) = outcome {
            self.reject(now, signal, format!("{why}: {reason}"));
        }
        Ok(false)
    }

    /// A split on `id`: every order working on it is cancelled (its price
    /// and units are at the old scale). Engine-own, like the delisting
    /// exit's cancels: the strategy sees them leave its open orders, with
    /// no `on_rejected`; a refusal is recorded and logged.
    async fn cancel_for_split(
        &mut self,
        id: &InstrumentId,
        now: Timestamp,
    ) -> Result<(), EngineError> {
        let working: Vec<OrderId> = self
            .broker
            .open_orders()
            .into_iter()
            .filter(|o| o.instrument == *id)
            .map(|o| o.id.clone())
            .collect();
        for oid in working {
            tracing::warn!(order = %self.broker.client_order_id(&oid), instrument = %id, "split: cancelling order");
            if let Err(e) = self.broker.cancel(oid.clone()).await {
                let reason = format!("split: {}", refusal(e)?);
                self.reject(now, Signal::Cancel(oid), reason);
            }
        }
        Ok(())
    }

    fn reject(&mut self, at: Timestamp, signal: Signal, reason: String) {
        tracing::warn!(%reason, "signal rejected");
        self.report.rejections.push(Rejection {
            at: Some(at),
            signal,
            reason,
        });
    }

    /// Sends each signal through risk to the broker. A refused order is
    /// recorded and the loop goes on; any other broker error stops the run
    /// (see [`ExchangeError::is_order_rejection`]).
    /// Sends each signal through risk to the broker and tells the strategy
    /// what became of it (`on_order` / `on_rejected`). Signals the strategy
    /// submits from those hooks wait in `ctx` for the next event.
    async fn route(
        &mut self,
        ctx: &mut Context,
        strategy: &mut dyn Strategy,
        signals: Vec<Signal>,
    ) -> Result<(), EngineError> {
        self.routed.clear();
        for signal in signals {
            let outcome = match &signal {
                Signal::Cancel(id) => match self.broker.cancel(id.clone()).await {
                    Ok(()) => {
                        metrics::counter!(m::CANCELS).increment(1);
                        tracing::info!(order = %self.broker.client_order_id(id), "cancel requested");
                        Ok(())
                    }
                    Err(e) => Err(refusal(e)?),
                },
                // No order: the broker moves margin at once (or refuses).
                Signal::AdjustMargin { instrument, delta } => {
                    if ctx.instrument(instrument).is_none() {
                        metrics::counter!(m::REJECTED, "source" => "risk", "code" => "risk")
                            .increment(1);
                        Err(format!("{instrument} is not in the whitelist"))
                    } else {
                        match self.broker.adjust_margin(instrument, *delta).await {
                            Ok(()) => {
                                tracing::info!(
                                    %instrument,
                                    added = delta.is_positive(),
                                    "isolated margin adjusted"
                                );
                                tracing::debug!(%instrument, delta = %delta.get(), "margin change");
                                Ok(())
                            }
                            Err(e) => Err(refusal(e)?),
                        }
                    }
                }
                // No order: the broker moves cash between two wallets at
                // once (or refuses). Both venues must be the universe's.
                Signal::Transfer { from, to, amount } => {
                    let ours = |v: &bot_core::VenueId| ctx.instruments().any(|i| i.id.venue() == v);
                    if from == to || !amount.is_positive() || !ours(from) || !ours(to) {
                        metrics::counter!(m::REJECTED, "source" => "risk", "code" => "risk")
                            .increment(1);
                        Err(format!(
                            "a transfer needs a positive amount between two venues of the \
                             whitelist (got {from} to {to})"
                        ))
                    } else {
                        match self.broker.transfer(from, to, *amount).await {
                            Ok(()) => {
                                tracing::info!(%from, %to, "funds transferred");
                                tracing::debug!(%from, %to, amount = %amount.get(), "transfer");
                                Ok(())
                            }
                            Err(e) => Err(refusal(e)?),
                        }
                    }
                }
                Signal::Submit { instrument, .. } | Signal::Reduce { instrument, .. }
                    if ctx.halted(instrument) =>
                {
                    metrics::counter!(m::REJECTED, "source" => "risk", "code" => "halted")
                        .increment(1);
                    Err("instrument is halted: no orders until it resumes".to_owned())
                }
                // A reduce-only order can't open anything: never refused here.
                Signal::Submit {
                    instrument,
                    side,
                    size,
                    kind,
                } if ctx.delisting(instrument).is_some()
                    && opens(ctx, instrument, *side, *size, *kind) =>
                {
                    metrics::counter!(m::REJECTED, "source" => "risk", "code" => "delisting")
                        .increment(1);
                    Err("instrument is scheduled for delisting: only orders that reduce the position".to_owned())
                }
                Signal::Submit {
                    instrument,
                    side,
                    size,
                    kind,
                } if opens(ctx, instrument, *side, *size, *kind)
                    && guarded(ctx, self.filings, &self.depeg, instrument).is_some() =>
                {
                    let (code, why) = guarded(ctx, self.filings, &self.depeg, instrument)
                        .unwrap_or(("risk", "refused"));
                    metrics::counter!(m::REJECTED, "source" => "risk", "code" => code).increment(1);
                    Err(why.to_owned())
                }
                Signal::Submit {
                    instrument,
                    side,
                    size,
                    kind,
                } if self.day_tripped(ctx) && opens(ctx, instrument, *side, *size, *kind) => {
                    metrics::counter!(m::REJECTED, "source" => "risk", "code" => "daily_loss")
                        .increment(1);
                    Err(risk::RiskRejection::DailyLoss.to_string())
                }
                Signal::Submit {
                    instrument,
                    side,
                    size,
                    kind,
                } if opens(ctx, instrument, *side, *size, *kind)
                    && stale(ctx, self.stale_after_bars, instrument) =>
                {
                    metrics::counter!(m::REJECTED, "source" => "risk", "code" => "stale")
                        .increment(1);
                    Err(risk::RiskRejection::Stale.to_string())
                }
                Signal::Submit { .. } | Signal::Reduce { .. } => {
                    let (instrument, side, size, kind, reduce) = match &signal {
                        Signal::Submit {
                            instrument,
                            side,
                            size,
                            kind,
                        } => (instrument, side, size, kind, false),
                        Signal::Reduce {
                            instrument,
                            side,
                            qty,
                            kind,
                        } => (instrument, side, &Size::Base(*qty), kind, true),
                        Signal::Cancel(_)
                        | Signal::AdjustMargin { .. }
                        | Signal::Transfer { .. } => continue,
                    };
                    let reference = ctx.last_candle(instrument).map(|c| c.close);
                    let now = ctx.now().unwrap_or(Timestamp::from_millis(i64::MIN));
                    let market = risk::MarketPrices {
                        last_close: reference,
                        average: ctx
                            .instrument(instrument)
                            .and_then(|i| i.average_price(ctx.history(instrument), now)),
                    };
                    let id = self.mint_id();
                    match risk::to_order(
                        id,
                        ctx.instrument(instrument),
                        *side,
                        *size,
                        *kind,
                        market,
                        now,
                    )
                    .and_then(|o| {
                        if reduce {
                            o.with_reduce_only().map_err(risk::RiskRejection::Invalid)
                        } else {
                            within_budget(
                                ctx,
                                self.max_exposure,
                                &self.exposure_groups,
                                &self.routed,
                                o,
                            )
                        }
                    }) {
                        Ok(order) => {
                            let (id, instrument, side) =
                                (order.id.clone(), order.instrument.clone(), order.side);
                            let started = std::time::Instant::now();
                            match self.broker.submit(order.clone()).await {
                                Ok(_) => {
                                    self.accepted(&order, started, reference);
                                    self.routed.push((
                                        order.instrument.clone(),
                                        routed_addition(ctx, &order),
                                    ));
                                    metrics::counter!(
                                        m::ORDERS,
                                        "instrument" => instrument.to_string(),
                                        "side" => side_label(side),
                                    )
                                    .increment(1);
                                    tracing::info!(order = %self.broker.client_order_id(&id), %instrument, ?side, "order submitted");
                                    self.report.placed.push(Placed {
                                        id,
                                        kind: order.kind,
                                        reduce_only: order.reduce_only(),
                                        exit: None,
                                    });
                                    strategy.on_order(ctx, &order);
                                    Ok(())
                                }
                                Err(e) => Err(refusal(e)?),
                            }
                        }
                        Err(r) => {
                            let code = match r {
                                risk::RiskRejection::OverExposure => "exposure",
                                // One code for every group: the name is in
                                // the reason and the log line, and alert
                                // rules key on codes, not on config.
                                risk::RiskRejection::OverGroupExposure { .. } => "group_exposure",
                                _ => "risk",
                            };
                            metrics::counter!(m::REJECTED, "source" => "risk", "code" => code)
                                .increment(1);
                            Err(r.to_string())
                        }
                    }
                }
            };
            if let Err(reason) = outcome {
                tracing::info!(%reason, "signal rejected");
                strategy.on_rejected(ctx, &signal, &reason);
                self.report.rejections.push(Rejection {
                    at: ctx.now(),
                    signal,
                    reason,
                });
            }
        }
        Ok(())
    }
}

/// Turns a broker error into the reason a signal was refused, or into the
/// error that stops the run when it isn't a refusal of this one order.
fn refusal(e: ExchangeError) -> Result<String, EngineError> {
    if e.is_order_rejection() {
        let code = match &e {
            ExchangeError::Venue { code, .. } => code.to_string(),
            ExchangeError::UnknownOrder(_) => "unknown_order".to_owned(),
            ExchangeError::UnknownInstrument(_) => "unknown_instrument".to_owned(),
            _ => "refused".to_owned(),
        };
        metrics::counter!(m::REJECTED, "source" => "broker", "code" => code).increment(1);
        Ok(e.to_string())
    } else {
        Err(e.into())
    }
}

fn side_label(side: bot_core::Side) -> &'static str {
    match side {
        bot_core::Side::Buy => "buy",
        bot_core::Side::Sell => "sell",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests_support::{HOUR, TestProvider, btcusdt, candle};
    use bot_core::{Fee, Liquidity, Notional, Price, Qty};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    fn config() -> EngineConfig {
        EngineConfig {
            whitelist: vec![btcusdt().id.clone()],
            history_len: 10,
            ..Default::default()
        }
    }

    fn buy_and_hold(quote: &str) -> (Box<dyn Strategy>, Params) {
        let params = Params::from_toml(&format!(
            "coin = \"binance:BTCUSDT\"\nquote_amount = \"{quote}\"\n\
             fee = \"0.001\"\nslippage_bps = \"0\""
        ))
        .unwrap();
        (strategy::build("buy_and_hold", &params).unwrap(), params)
    }

    /// c0 decides the buy at close 100; c1 opens at 101.
    fn three_candles() -> Vec<MarketEvent> {
        vec![
            MarketEvent::Candle(candle(0, ["100", "101", "99", "100"])),
            MarketEvent::Candle(candle(1, ["101", "103", "100", "102"])),
            MarketEvent::Candle(candle(2, ["102", "104", "101", "103"])),
        ]
    }

    async fn run_with(slippage_bps: Decimal, fee_rate: Decimal) -> RunReport {
        let provider = TestProvider::new(three_candles(), slippage_bps, fee_rate);
        let (mut s, params) = buy_and_hold("1000");
        run(&provider, s.as_mut(), params, &config()).await.unwrap()
    }

    /// buy_and_hold, 1000 USDT budget, 0.1% taker fee in base, no slippage.
    /// Expected (confirmed by owner, 2026-10-22):
    ///   fill  = c1 open = 101, ts = c1 open_time
    ///   qty   = 1000 / 101 = 9.900990.. -> lot 0.00001 -> 9.90099 BTC
    ///   spend = 9.90099 * 101 = 999.99999 USDT (<= 1000)
    ///   fee   = 9.90099 * 0.001 = 0.00990099 BTC
    ///   held  = 9.90099 - 0.00990099 = 9.89108901 BTC, basis 999.99999
    #[tokio::test]
    async fn market_buy_fills_at_next_open() {
        let r = run_with(dec!(0), dec!(0.001)).await;
        assert_eq!(r.events, 3);
        assert!(r.rejections.is_empty());
        assert_eq!(r.fills.len(), 1, "buys once, then holds");
        let f = &r.fills[0];
        assert_eq!(f.price, Price::new(dec!(101)));
        assert_eq!(f.ts, Timestamp::from_millis(HOUR));
        assert_eq!(f.qty, Qty::new(dec!(9.90099)));
        assert_eq!(f.fee, Fee::Base(Qty::new(dec!(0.00990099))));
        assert_eq!(f.liquidity, Liquidity::Taker);

        let pos = &r.positions[0];
        assert_eq!(pos.qty(), Qty::new(dec!(9.89108901)));
        assert_eq!(pos.cost_basis(), Notional::new(dec!(999.99999)));
        assert!(pos.cost_basis() <= Notional::new(dec!(1000)));
        assert_eq!(pos.realized_pnl(), Notional::ZERO);
    }

    /// Same with 10 bps slippage (confirmed by owner, 2026-10-22):
    ///   price = 101 * 1.001 = 101.101 -> up to tick 101.11
    ///   qty   = 1000 / 101.11 = 9.890218.. -> 9.89021 BTC
    ///   spend = 9.89021 * 101.11 = 999.9991331 USDT (one more lot: 1000.0001442)
    ///   held  = 9.89021 - 0.00989021 = 9.88031979 BTC
    #[tokio::test]
    async fn slippage_moves_fill_against_buyer() {
        let r = run_with(dec!(10), dec!(0.001)).await;
        assert_eq!(r.fills[0].price, Price::new(dec!(101.11)));
        assert_eq!(r.fills[0].qty, Qty::new(dec!(9.89021)));
        assert_eq!(r.positions[0].qty(), Qty::new(dec!(9.88031979)));
        assert_eq!(
            r.positions[0].cost_basis(),
            Notional::new(dec!(999.9991331))
        );
    }

    #[tokio::test]
    async fn no_fill_without_a_next_candle() {
        let provider = TestProvider::new(three_candles()[..1].to_vec(), dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let r = run(&provider, s.as_mut(), params, &config()).await.unwrap();
        assert!(r.fills.is_empty());
        assert!(r.positions[0].is_flat());
    }

    #[tokio::test]
    async fn too_small_buy_is_rejected_not_fatal() {
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("4");
        let r = run(&provider, s.as_mut(), params, &config()).await.unwrap();
        assert_eq!(r.events, 3);
        assert!(r.fills.is_empty());
        assert_eq!(r.rejections.len(), 1);
        assert_eq!(r.rejections[0].reason, "notional below instrument minimum");
    }

    /// Submits the signals listed for each candle (by index).
    struct Script(Vec<Vec<Signal>>, usize);
    impl Strategy for Script {
        fn name(&self) -> &str {
            "script"
        }
        fn on_candle(&mut self, _ctx: &mut Context, _c: &Candle) -> Vec<Signal> {
            let out = self.0.get(self.1).cloned().unwrap_or_default();
            self.1 += 1;
            out
        }
    }

    fn budget_buy(quote: Decimal) -> Signal {
        Signal::Submit {
            instrument: btcusdt().id.clone(),
            side: Side::Buy,
            size: Size::Quote(Notional::new(quote)),
            kind: OrderKind::Market,
        }
    }

    /// Held 3 BTC (basis 300), budget 500. c0 (close 100): 3·100 = 300
    /// held + a 200 budget buy = 500, exactly the budget: placed, fills at
    /// c1's open 101 (200/101 = 1.98019 BTC, no fee). c1 (close 102):
    /// 4.98019·102 = 507.97938 held, already past 500: another 200 buy is
    /// refused; a sale at c2 still goes through.
    #[tokio::test]
    async fn the_exposure_budget_refuses_buys_past_it_and_never_a_sale() {
        let held = Position::from_parts(
            btcusdt().id.clone(),
            Qty::new(dec!(3)),
            Notional::new(dec!(300)),
            Notional::ZERO,
        )
        .unwrap();
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.prior = Some(held);
        let sell = Signal::Submit {
            instrument: btcusdt().id.clone(),
            side: Side::Sell,
            size: Size::Base(Qty::new(dec!(1))),
            kind: OrderKind::Market,
        };
        let mut s = Script(
            vec![
                vec![budget_buy(dec!(200))],
                vec![budget_buy(dec!(200))],
                vec![sell],
            ],
            0,
        );
        let cfg = EngineConfig {
            max_exposure: Some(Notional::new(dec!(500))),
            ..config()
        };
        let r = run(&provider, &mut s, Params::default(), &cfg)
            .await
            .unwrap();
        assert_eq!(r.fills.len(), 1);
        assert_eq!(r.fills[0].qty, Qty::new(dec!(1.98019)));
        assert_eq!(r.rejections.len(), 1);
        assert_eq!(
            r.rejections[0].at,
            Some(Timestamp::from_millis(2 * HOUR - 1))
        );
        assert_eq!(
            r.rejections[0].reason,
            risk::RiskRejection::OverExposure.to_string()
        );
        // 499.99 refuses the first buy too (500 > 499.99).
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.prior = r.positions.first().map(|_| {
            Position::from_parts(
                btcusdt().id.clone(),
                Qty::new(dec!(3)),
                Notional::new(dec!(300)),
                Notional::ZERO,
            )
            .unwrap()
        });
        let mut s = Script(vec![vec![budget_buy(dec!(200))]], 0);
        let cfg = EngineConfig {
            max_exposure: Some(Notional::new(dec!(499.99))),
            ..config()
        };
        let r = run(&provider, &mut s, Params::default(), &cfg)
            .await
            .unwrap();
        assert!(r.fills.is_empty());
        assert_eq!(r.rejections.len(), 1);
    }

    /// A working order counts: c0 rests a limit buy of 1 BTC at 50 (never
    /// fills; valued at the last close, 1·100). Budget 250, flat. c1
    /// (close 102): working 1·102 + a 200 budget buy = 302 > 250: refused,
    /// though 200 alone would fit.
    #[tokio::test]
    async fn working_orders_count_against_the_budget() {
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let rest = Signal::Submit {
            instrument: btcusdt().id.clone(),
            side: Side::Buy,
            size: Size::Base(Qty::new(dec!(1))),
            kind: OrderKind::Limit {
                price: Price::new(dec!(50)),
                tif: bot_core::TimeInForce::Gtc,
            },
        };
        let mut s = Script(vec![vec![rest], vec![budget_buy(dec!(200))]], 0);
        let cfg = EngineConfig {
            max_exposure: Some(Notional::new(dec!(250))),
            ..config()
        };
        let r = run(&provider, &mut s, Params::default(), &cfg)
            .await
            .unwrap();
        assert!(r.fills.is_empty());
        assert_eq!(r.rejections.len(), 1);
        assert_eq!(
            r.rejections[0].at,
            Some(Timestamp::from_millis(2 * HOUR - 1))
        );
    }

    /// Orders routed on the same event count against each other: budget
    /// 300, flat, two 200 budget buys at c0 (close 100). The first: 0 +
    /// 200 = 200, placed (fills at c1's open 101: 200/101 = 1.98019 BTC).
    /// The second: 200 already routed + 200 = 400 > 300, refused, though
    /// the context's working orders (as of c0's settle) hold neither.
    #[tokio::test]
    async fn orders_routed_on_one_event_share_the_budget() {
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let mut s = Script(vec![vec![budget_buy(dec!(200)), budget_buy(dec!(200))]], 0);
        let cfg = EngineConfig {
            max_exposure: Some(Notional::new(dec!(300))),
            ..config()
        };
        let r = run(&provider, &mut s, Params::default(), &cfg)
            .await
            .unwrap();
        assert_eq!(r.fills.len(), 1);
        assert_eq!(r.fills[0].qty, Qty::new(dec!(1.98019)));
        assert_eq!(r.rejections.len(), 1);
        assert_eq!(r.rejections[0].at, Some(Timestamp::from_millis(HOUR - 1)));
        assert_eq!(
            r.rejections[0].reason,
            risk::RiskRejection::OverExposure.to_string()
        );
    }

    #[tokio::test]
    async fn venue_refusing_one_order_is_not_fatal() {
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.submit_error = Some(-2010);
        let (mut s, params) = buy_and_hold("1000");
        let r = run(&provider, s.as_mut(), params, &config()).await.unwrap();
        assert_eq!(r.events, 3);
        assert_eq!(r.rejections.len(), 1);
        assert_eq!(r.rejections[0].reason, "venue error -2010: test");
    }

    #[tokio::test]
    async fn bad_credentials_stop_the_run() {
        // Seen on testnet: -2015 was recorded as a rejection, and the run
        // went on for minutes looking healthy while no order could ever
        // be placed.
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.submit_error = Some(-2015);
        let (mut s, params) = buy_and_hold("1000");
        let err = run(&provider, s.as_mut(), params, &config())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            EngineError::Exchange(ExchangeError::Venue { code: -2015, .. })
        ));
    }

    /// Fault matrix 6, the engine's side: a broker whose books fail to
    /// store a venue fill errors from settle, and the run stops there
    /// (not a rejection: the next start's reconcile recovers the fill).
    /// The buy decided on the first candle fills on the second, so the
    /// run ends with that error.
    #[tokio::test]
    async fn a_books_failure_in_settle_stops_the_run() {
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.books_fail_on_fill = true;
        let (mut s, params) = buy_and_hold("1000");
        let err = run(&provider, s.as_mut(), params, &config())
            .await
            .unwrap_err();
        assert!(
            matches!(err, EngineError::Exchange(ExchangeError::PaperBooks(_))),
            "{err}"
        );
    }

    #[tokio::test]
    async fn strategy_starts_with_the_brokers_positions() {
        struct Peek(Option<Position>);
        impl Strategy for Peek {
            fn name(&self) -> &str {
                "peek"
            }
            fn on_start(&mut self, ctx: &mut Context) {
                self.0 = Some(ctx.position(&btcusdt().id));
            }
        }
        let held = Position::from_parts(
            btcusdt().id.clone(),
            Qty::new(dec!(2)),
            Notional::new(dec!(200)),
            Notional::ZERO,
        )
        .unwrap();
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.prior = Some(held.clone());
        let mut s = Peek(None);
        run(&provider, &mut s, Params::default(), &config())
            .await
            .unwrap();
        assert_eq!(s.0, Some(held));
    }

    type Snap = Vec<(
        metrics_util::CompositeKey,
        Option<metrics::Unit>,
        Option<metrics::SharedString>,
        metrics_util::debugging::DebugValue,
    )>;

    /// The metric `name` whose labels include all of `labels`. Take `snap`
    /// once per check: each snapshot resets the recorder's counters.
    fn find<'a>(
        snap: &'a Snap,
        name: &str,
        labels: &[(&str, &str)],
    ) -> Option<&'a metrics_util::debugging::DebugValue> {
        snap.iter()
            .find(|(k, _, _, _)| {
                k.key().name() == name
                    && labels.iter().all(|(lk, lv)| {
                        k.key().labels().any(|l| l.key() == *lk && l.value() == *lv)
                    })
            })
            .map(|(_, _, _, v)| v)
    }

    fn counter(snap: &Snap, name: &str, labels: &[(&str, &str)]) -> Option<u64> {
        match find(snap, name, labels)? {
            metrics_util::debugging::DebugValue::Counter(c) => Some(*c),
            _ => None,
        }
    }

    fn gauge(snap: &Snap, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        match find(snap, name, labels)? {
            metrics_util::debugging::DebugValue::Gauge(g) => Some(g.into_inner()),
            _ => None,
        }
    }

    /// One buy over three candles: 3 events, 1 accepted order, 1 taker
    /// fill, and the last-candle gauge at c2's close (10799.999 s).
    #[tokio::test]
    async fn records_events_orders_and_fills() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        run_with(dec!(0), dec!(0.001)).await;
        let snap = snapshotter.snapshot().into_vec();

        let btc = btcusdt().id.to_string();
        assert_eq!(counter(&snap, m::EVENTS, &[]), Some(3));
        assert_eq!(
            counter(&snap, m::ORDERS, &[("instrument", &btc), ("side", "buy")]),
            Some(1)
        );
        assert_eq!(counter(&snap, m::FILLS, &[("liquidity", "taker")]), Some(1));
        assert_eq!(
            gauge(&snap, m::LAST_CANDLE, &[("instrument", &btc)]),
            Some(10_799.999)
        );
    }

    fn histogram(snap: &Snap, name: &str, labels: &[(&str, &str)]) -> Option<Vec<f64>> {
        match find(snap, name, labels)? {
            metrics_util::debugging::DebugValue::Histogram(h) => {
                Some(h.iter().map(|v| v.into_inner()).collect())
            }
            _ => None,
        }
    }

    /// Signed against the trader, by hand: a buy at 101.11 against 100 is
    /// 1.11 / 100 = 111 bps worse; a sell at 98.90 against 100 is 110 bps
    /// worse; a sell at 100.5 is 50 bps better (−50).
    #[test]
    fn slippage_is_signed_against_the_trader() {
        let p = |s: &str| s.parse::<Price>().unwrap();
        assert_eq!(
            slippage_bps(Side::Buy, p("100"), p("101.11")),
            Some(dec!(111))
        );
        assert_eq!(
            slippage_bps(Side::Sell, p("100"), p("98.90")),
            Some(dec!(110))
        );
        assert_eq!(
            slippage_bps(Side::Sell, p("100"), p("100.5")),
            Some(dec!(-50))
        );
        assert_eq!(
            slippage_bps(Side::Buy, p("100"), p("99.5")),
            Some(dec!(-50))
        );
    }

    /// Market orders against the decision close, stop-market against the
    /// stop; limits and stop-limits not measured.
    #[test]
    fn the_reference_is_the_close_or_the_stop() {
        let id = btcusdt().id.clone();
        let close = Some(Price::new(dec!(100)));
        let order = |kind| {
            Order::new(bot_core::OrderSpec {
                id: OrderId::new("o-1").unwrap(),
                instrument: id.clone(),
                side: Side::Buy,
                size: Size::Base(Qty::new(dec!(1))),
                kind,
                created_at: Timestamp::from_millis(0),
            })
            .unwrap()
        };
        let stop = Price::new(dec!(105));
        let limit = OrderKind::Limit {
            price: stop,
            tif: bot_core::TimeInForce::Gtc,
        };
        assert_eq!(
            slippage_reference(&order(OrderKind::Market), close),
            Some(("market", Price::new(dec!(100))))
        );
        assert_eq!(slippage_reference(&order(OrderKind::Market), None), None);
        assert_eq!(
            slippage_reference(&order(OrderKind::StopMarket { stop }), close),
            Some(("stop", stop))
        );
        assert_eq!(slippage_reference(&order(limit), close), None);
    }

    /// 10 bps paper slippage. Buy 0.1 decided at c0's close 100, filled at
    /// c1's open 101 · 1.001 = 101.101 → tick up 101.11: +111 bps. Sell
    /// 0.1 decided at c1's close 100, filled at c2's open 99 · 0.999 =
    /// 98.901 → tick down 98.90: +110 bps. One ack per order.
    #[tokio::test]
    async fn records_fill_slippage_against_the_decision_close() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let events = vec![
            MarketEvent::Candle(candle(0, ["100", "100", "100", "100"])),
            MarketEvent::Candle(candle(1, ["101", "101", "100", "100"])),
            MarketEvent::Candle(candle(2, ["99", "99", "99", "99"])),
        ];
        let provider = TestProvider::new(events, dec!(10), dec!(0));
        let id = btcusdt().id.clone();
        let mut s = Scripted(vec![
            (0, market(&id, Side::Buy, dec!(0.1))),
            (1, market(&id, Side::Sell, dec!(0.1))),
        ]);
        let r = run(&provider, &mut s, Params::default(), &config())
            .await
            .unwrap();
        assert_eq!(r.fills.len(), 2);
        let snap = snapshotter.snapshot().into_vec();
        let labels = |side| [("venue", "binance"), ("side", side), ("kind", "market")];
        assert_eq!(
            histogram(&snap, m::FILL_SLIPPAGE, &labels("buy")),
            Some(vec![111.0])
        );
        assert_eq!(
            histogram(&snap, m::FILL_SLIPPAGE, &labels("sell")),
            Some(vec![110.0])
        );
        let acks = histogram(&snap, m::ORDER_ACK, &[("venue", "binance")]).unwrap();
        assert_eq!(acks.len(), 2);
    }

    /// A submit that blocks 30 ms is recorded as at least that long (the
    /// wall clock: only the lower bound is exact).
    #[tokio::test]
    async fn records_the_time_a_submit_took() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.submit_delay = Some(Duration::from_millis(30));
        let (mut s, params) = buy_and_hold("1000");
        run(&provider, s.as_mut(), params, &config()).await.unwrap();
        let snap = snapshotter.snapshot().into_vec();
        let acks = histogram(&snap, m::ORDER_ACK, &[("venue", "binance")]).unwrap();
        assert_eq!(acks.len(), 1);
        assert!((0.03..10.0).contains(&acks[0]), "{acks:?}");
    }

    /// Bids a limit at twice the last close.
    struct Overbid;
    impl Strategy for Overbid {
        fn name(&self) -> &str {
            "overbid"
        }
        fn on_candle(&mut self, _: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
            vec![Signal::Submit {
                instrument: c.instrument.clone(),
                side: bot_core::Side::Buy,
                size: bot_core::Size::Base(Qty::new(dec!(1))),
                kind: bot_core::OrderKind::Limit {
                    price: Price::new(c.close.get() * dec!(2)),
                    tif: bot_core::TimeInForce::Gtc,
                },
            }]
        }
    }

    /// With BTCUSDT's band (buys up to 1.2x the average) a limit at 2x the
    /// close is refused before the broker, each bar, as Binance would with
    /// -1013. The test candles' average is their close (quote volume =
    /// close, volume 1). Without a band the same bids are accepted.
    #[tokio::test]
    async fn limit_beyond_the_price_band_is_refused_by_risk() {
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.instrument = bot_core::Instrument::new(bot_core::InstrumentSpec {
            max_open_orders: None,
            max_open_stops: None,
            price_band: Some(bot_core::PriceBand {
                bid_up: dec!(1.2),
                bid_down: dec!(0.5),
                ask_up: dec!(2),
                ask_down: dec!(0.8),
                avg_minutes: 5,
            }),
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let r = run(&provider, &mut Overbid, Params::default(), &config())
            .await
            .unwrap();
        assert_eq!(r.rejections.len(), 3);
        assert_eq!(
            r.rejections[0].reason,
            "price outside the venue's band around its average price"
        );
        let plain = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let r = run(&plain, &mut Overbid, Params::default(), &config())
            .await
            .unwrap();
        assert!(r.rejections.is_empty(), "{:?}", r.rejections);
    }

    #[tokio::test]
    async fn records_rejections_by_source() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        // 4 USDT is under the 5 USDT minimum: risk refuses it.
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("4");
        run(&provider, s.as_mut(), params, &config()).await.unwrap();
        let snap = snapshotter.snapshot().into_vec();
        assert_eq!(counter(&snap, m::REJECTED, &[("source", "risk")]), Some(1));

        // The venue refusing one order is counted under its code.
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.submit_error = Some(-2010);
        let (mut s, params) = buy_and_hold("1000");
        run(&provider, s.as_mut(), params, &config()).await.unwrap();
        let snap = snapshotter.snapshot().into_vec();
        assert_eq!(
            counter(
                &snap,
                m::REJECTED,
                &[("source", "broker"), ("code", "-2010")]
            ),
            Some(1)
        );
    }

    /// One snapshot per event; the last shows the run's end state: 3
    /// events, the one fill, the held position and c2 as the last candle.
    #[tokio::test]
    async fn observer_sees_every_event() {
        struct Keep(Vec<Snapshot>);
        impl Observer for Keep {
            fn on_snapshot(&mut self, s: &Snapshot) {
                self.0.push(s.clone());
            }
        }
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0.001));
        let (mut s, params) = buy_and_hold("1000");
        let mut keep = Keep(Vec::new());
        let r = run_observed(&provider, s.as_mut(), params, &config(), &mut keep, None)
            .await
            .unwrap();
        assert_eq!(keep.0.len(), 3);
        let last = keep.0.last().unwrap();
        assert_eq!(last.events, 3);
        assert_eq!(last.fills, 1);
        // The one fill (the buy decided at c0, filled at c1's open) is
        // carried by c1's snapshot alone: an observer recording
        // `new_fills` sees each fill once.
        let carried: Vec<usize> = keep.0.iter().map(|s| s.new_fills.len()).collect();
        assert_eq!(carried, [0, 1, 0]);
        assert_eq!(keep.0[1].new_fills, r.fills);
        assert_eq!(last.positions, r.positions);
        assert!(last.open_orders.is_empty());
        assert_eq!(last.last_candles, vec![three_candles_last()]);
        assert_eq!(last.at, Some(three_candles_last().close_time));
        // The first snapshot is after c0: the buy is decided, not filled.
        assert_eq!(keep.0[0].fills, 0);
        assert_eq!(keep.0[0].open_orders.len(), 1);
    }

    fn three_candles_last() -> bot_core::Candle {
        match three_candles().pop() {
            Some(MarketEvent::Candle(c)) => c,
            other => panic!("{other:?}"),
        }
    }

    /// Two backfilled bars then a live one: all three reach the history,
    /// only the live one is a decision (buy_and_hold buys on it, at c2's
    /// close, and nothing fills since the feed ends there).
    #[tokio::test]
    async fn backfilled_candles_are_history_not_decisions() {
        struct Peek(Vec<usize>, usize);
        impl Strategy for Peek {
            fn name(&self) -> &str {
                "peek"
            }
            fn on_candle(&mut self, ctx: &mut Context, _: &bot_core::Candle) -> Vec<Signal> {
                self.0.push(ctx.history(&btcusdt().id).len());
                self.1 += 1;
                Vec::new()
            }
        }
        let mut events = three_candles();
        for e in events.iter_mut().take(2) {
            if let MarketEvent::Candle(c) = e {
                *e = MarketEvent::Backfill(c.clone());
            }
        }
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let mut s = Peek(Vec::new(), 0);
        let r = run(&provider, &mut s, Params::default(), &config())
            .await
            .unwrap();
        assert_eq!(r.events, 3);
        assert_eq!(s.1, 1, "one decision");
        assert_eq!(s.0, vec![3], "made with all three bars in history");
    }

    /// Counts candles it decides on; saves and restores that count.
    struct Counter {
        seen: u64,
        fills: Vec<(u64, bot_core::OrderId)>,
        refuse: bool,
    }

    impl Strategy for Counter {
        fn name(&self) -> &str {
            "counter"
        }
        fn on_candle(&mut self, _: &mut Context, _: &bot_core::Candle) -> Vec<Signal> {
            self.seen += 1;
            Vec::new()
        }
        fn on_fill(&mut self, _: &mut Context, f: &Fill) {
            self.fills.push((self.seen, f.order_id.clone()));
        }
        fn save_state(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({ "v": 1, "seen": self.seen }))
        }
        fn restore_state(
            &mut self,
            state: serde_json::Value,
            _: &Context,
        ) -> Result<(), strategy::StrategyError> {
            if self.refuse {
                return Err(strategy::StrategyError::State {
                    strategy: "counter".into(),
                    reason: "test".into(),
                });
            }
            self.seen = state["seen"].as_u64().unwrap();
            Ok(())
        }
    }

    struct Keep(Vec<Snapshot>);
    impl Observer for Keep {
        fn on_snapshot(&mut self, s: &Snapshot) {
            self.0.push(s.clone());
        }
    }

    fn counting(refuse: bool) -> Counter {
        Counter {
            seen: 0,
            fills: Vec::new(),
            refuse,
        }
    }

    /// Resumed at 10, three candles later the saved state says 13; a
    /// refused state starts from 0 instead.
    #[tokio::test]
    async fn state_is_restored_and_saved_each_event() {
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let resume = Some(serde_json::json!({ "v": 1, "seen": 10 }));
        let mut s = counting(false);
        let mut keep = Keep(Vec::new());
        run_observed(
            &provider,
            &mut s,
            Params::default(),
            &config(),
            &mut keep,
            resume.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            keep.0.last().unwrap().strategy_state,
            Some(serde_json::json!({ "v": 1, "seen": 13 }))
        );

        let mut s = counting(true);
        let mut keep = Keep(Vec::new());
        run_observed(
            &provider,
            &mut s,
            Params::default(),
            &config(),
            &mut keep,
            resume,
        )
        .await
        .unwrap();
        assert_eq!(s.seen, 3, "refused state: fresh run");
    }

    /// A fill recovered at startup reaches on_fill with the first decision
    /// event (c2), not during the warm-up backfill (c0, c1).
    #[tokio::test]
    async fn recovered_fills_arrive_with_the_first_decision_event() {
        let mut events = three_candles();
        for e in events.iter_mut().take(2) {
            if let MarketEvent::Candle(c) = e {
                *e = MarketEvent::Backfill(c.clone());
            }
        }
        let mut provider = TestProvider::new(events, dec!(0), dec!(0));
        let recovered = bot_core::Fill::new(bot_core::FillSpec {
            order_id: bot_core::OrderId::new("tbold-o-7").unwrap(),
            instrument: btcusdt().id.clone(),
            side: bot_core::Side::Buy,
            qty: Qty::new(dec!(1)),
            price: Price::new(dec!(100)),
            fee: Fee::Quote(Notional::ZERO),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(1),
        })
        .unwrap();
        provider.recovered = vec![recovered];
        let mut s = counting(false);
        let mut keep = Keep(Vec::new());
        let r = run_observed(
            &provider,
            &mut s,
            Params::default(),
            &config(),
            &mut keep,
            None,
        )
        .await
        .unwrap();
        // Taken from the broker only at c2: until then a saved mark must
        // not claim the strategy has them.
        let marks: Vec<Option<i64>> = keep.0.iter().map(|s| s.fills_mark).collect();
        assert_eq!(marks, vec![Some(0), Some(0), Some(1)]);
        // Delivered before c2's decision (seen still 0), exactly once.
        assert_eq!(
            s.fills,
            vec![(0, bot_core::OrderId::new("tbold-o-7").unwrap())]
        );
        assert_eq!(r.fills.len(), 1);
    }

    /// A 10-for-1 split between c1 and c2. Bought 2 at c1's open 1000
    /// (fee 0): the position becomes 20 units, basis still 2000; the
    /// resting limit buy (price at the old scale) is cancelled; history
    /// before the split is ÷ 10; c2, straddling it (open 1004 and high 1012
    /// old, low 99 and close 100.7 new), is judged against c1's rescaled
    /// close 100.5 (old if above 100.5·√10 ≈ 317.8): open 100.4, high
    /// 101.2, low 99, close 100.7. c3 is new-scale already.
    #[tokio::test]
    async fn a_split_rescales_units_history_and_cancels_orders() {
        #[derive(Default)]
        struct Probe {
            at_split: Option<(Qty, Notional, usize, Vec<[Price; 4]>)>,
            seen: Vec<[Price; 4]>,
        }
        fn px(c: &Candle) -> [Price; 4] {
            [c.open, c.high, c.low, c.close]
        }
        impl Strategy for Probe {
            fn name(&self) -> &str {
                "probe"
            }
            fn on_event(&mut self, ctx: &mut Context, e: &MarketEvent) -> Vec<Signal> {
                let id = btcusdt().id.clone();
                match e {
                    MarketEvent::Candle(c) => {
                        self.seen.push(px(c));
                        if ctx.history(&id).len() == 1 {
                            let buy = |kind, q| Signal::Submit {
                                instrument: id.clone(),
                                side: Side::Buy,
                                size: Size::Base(Qty::new(q)),
                                kind,
                            };
                            return vec![
                                buy(OrderKind::Market, dec!(2)),
                                buy(
                                    OrderKind::Limit {
                                        price: Price::new(dec!(500)),
                                        tif: bot_core::TimeInForce::Gtc,
                                    },
                                    dec!(1),
                                ),
                            ];
                        }
                    }
                    MarketEvent::CorporateAction(_) => {
                        let p = ctx.position(&id);
                        self.at_split = Some((
                            p.qty(),
                            p.cost_basis(),
                            ctx.open_orders(&id).count(),
                            ctx.history(&id).map(px).collect(),
                        ));
                    }
                    _ => {}
                }
                Vec::new()
            }
        }
        let split = bot_core::Split::new(bot_core::SplitSpec {
            instrument: btcusdt().id.clone(),
            ratio: dec!(10),
            at: Timestamp::from_millis(2 * HOUR + HOUR / 2),
        })
        .unwrap();
        let events = vec![
            MarketEvent::Candle(candle(0, ["1000", "1010", "990", "1000"])),
            MarketEvent::Candle(candle(1, ["1000", "1010", "990", "1005"])),
            MarketEvent::CorporateAction(CorpAction::Split(split)),
            MarketEvent::Candle(candle(2, ["1004", "1012", "99", "100.7"])),
            MarketEvent::Candle(candle(3, ["100.7", "102", "100", "101"])),
        ];
        let mut provider = TestProvider::new(events, dec!(0), dec!(0));
        provider.instrument = btcusdt();
        let mut probe = Probe::default();
        let r = run(&provider, &mut probe, Params::default(), &config())
            .await
            .unwrap();
        let p = |v: [&str; 4]| v.map(|s| Price::new(s.parse().unwrap()));
        let (qty, basis, open, history) = probe.at_split.unwrap();
        assert_eq!(qty, Qty::new(dec!(20)));
        assert_eq!(basis, Notional::new(dec!(2000)));
        assert_eq!(open, 0, "the old-scale limit buy is cancelled");
        assert_eq!(
            history,
            vec![
                p(["100", "101", "99", "100"]),
                p(["100", "101", "99", "100.5"])
            ]
        );
        assert_eq!(
            probe.seen[2..],
            [
                p(["100.4", "101.2", "99", "100.7"]),
                p(["100.7", "102", "100", "101"])
            ]
        );
        assert!(r.rejections.is_empty(), "{:?}", r.rejections);
        assert_eq!(r.fills.len(), 1);
        assert_eq!(r.positions[0].qty(), Qty::new(dec!(20)));
    }

    #[tokio::test]
    async fn feed_going_backwards_stops_the_run() {
        let mut events = three_candles();
        events.swap(1, 2);
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let err = run(&provider, s.as_mut(), params, &config())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::OutOfOrder { .. }));
    }

    #[tokio::test]
    async fn refuses_provider_without_the_asset_class() {
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.classes = vec![bot_core::AssetClass::UsEquity];
        let (mut s, params) = buy_and_hold("1000");
        let err = run(&provider, s.as_mut(), params, &config())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::UnsupportedAssetClass(_)));
    }

    /// The strategy's view must match the broker after the fill, and the
    /// fill must reach on_fill before the filling candle joins history.
    #[tokio::test]
    async fn on_fill_runs_before_the_filling_candle_is_visible() {
        struct Probe {
            inner: Box<dyn Strategy>,
            seen: Vec<(usize, Qty)>,
        }
        impl Strategy for Probe {
            fn name(&self) -> &str {
                "probe"
            }
            fn on_event(&mut self, ctx: &mut Context, e: &MarketEvent) -> Vec<Signal> {
                self.inner.on_event(ctx, e)
            }
            fn on_fill(&mut self, ctx: &mut Context, f: &Fill) {
                let id = &f.instrument;
                self.seen
                    .push((ctx.history(id).len(), ctx.position(id).qty()));
            }
        }
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0.001));
        let (inner, params) = buy_and_hold("1000");
        let mut probe = Probe {
            inner,
            seen: Vec::new(),
        };
        run(&provider, &mut probe, params, &config()).await.unwrap();
        // Fill at c1's open: only c0 in history; position already updated.
        assert_eq!(probe.seen, vec![(1, Qty::new(dec!(9.89108901)))]);
    }

    /// A strategy sees its resting order's id through the context and can
    /// cancel it; the next settle shows it gone.
    #[tokio::test]
    async fn strategy_sees_open_orders_and_cancels_by_id() {
        #[derive(Default)]
        struct Canceller {
            seen: Vec<Vec<String>>,
        }
        impl Strategy for Canceller {
            fn name(&self) -> &str {
                "canceller"
            }
            fn on_candle(&mut self, ctx: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
                let open: Vec<_> = ctx
                    .open_orders(&c.instrument)
                    .map(|o| o.id.clone())
                    .collect();
                self.seen
                    .push(open.iter().map(|id| id.to_string()).collect());
                match self.seen.len() {
                    // Rest a buy far below the market: never fills.
                    1 => vec![Signal::Submit {
                        instrument: c.instrument.clone(),
                        side: bot_core::Side::Buy,
                        size: bot_core::Size::Base(Qty::new(dec!(1))),
                        kind: bot_core::OrderKind::Limit {
                            price: Price::new(dec!(50)),
                            tif: bot_core::TimeInForce::Gtc,
                        },
                    }],
                    2 => open.into_iter().map(Signal::Cancel).collect(),
                    _ => Vec::new(),
                }
            }
        }
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let mut s = Canceller::default();
        let r = run(&provider, &mut s, Params::default(), &config())
            .await
            .unwrap();
        assert_eq!(s.seen, vec![vec![], vec!["o-1".to_owned()], vec![]]);
        assert!(r.rejections.is_empty());
        assert!(r.fills.is_empty());
    }

    /// The strategy hears what became of each signal before any fill of it:
    /// c0 sends a 4 USDT buy (under the 5 USDT minimum: refused by risk)
    /// and a 1 BTC market buy, which becomes `o-2` (ids are minted per
    /// signal, refused ones included) and fills at c1's open under that id.
    /// A venue refusal (`-2010`) is reported the same way.
    #[tokio::test]
    async fn strategy_hears_placed_orders_and_refusals() {
        #[derive(Default)]
        struct Listener {
            log: Vec<String>,
        }
        impl Strategy for Listener {
            fn name(&self) -> &str {
                "listener"
            }
            fn on_candle(&mut self, _: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
                if !self.log.is_empty() {
                    return Vec::new();
                }
                self.log.push("decide".into());
                let buy = |size| Signal::Submit {
                    instrument: c.instrument.clone(),
                    side: bot_core::Side::Buy,
                    size,
                    kind: bot_core::OrderKind::Market,
                };
                vec![
                    buy(bot_core::Size::Quote(bot_core::Notional::new(dec!(4)))),
                    buy(bot_core::Size::Base(Qty::new(dec!(1)))),
                ]
            }
            fn on_order(&mut self, _: &mut Context, o: &Order) {
                self.log.push(format!("placed {}", o.id));
            }
            fn on_rejected(&mut self, _: &mut Context, _: &Signal, reason: &str) {
                self.log.push(format!("refused: {reason}"));
            }
            fn on_fill(&mut self, _: &mut Context, f: &Fill) {
                self.log.push(format!("fill {}", f.order_id));
            }
        }
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let mut s = Listener::default();
        run(&provider, &mut s, Params::default(), &config())
            .await
            .unwrap();
        assert_eq!(
            s.log,
            vec![
                "decide",
                "refused: notional below instrument minimum",
                "placed o-2",
                "fill o-2"
            ]
        );

        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.submit_error = Some(-2010);
        let mut s = Listener::default();
        run(&provider, &mut s, Params::default(), &config())
            .await
            .unwrap();
        assert_eq!(s.log[2], "refused: venue error -2010: test");
    }

    /// A strategy that reports a fault stops the run, and nothing it
    /// queued in the failing call reaches the broker: c0's buy is placed,
    /// c1's buy (queued in the same call that failed) never is.
    #[tokio::test]
    async fn a_strategy_fault_stops_the_run_before_routing() {
        #[derive(Default)]
        struct Breaks {
            bars: usize,
            placed: Vec<String>,
            fault: Option<String>,
        }
        impl Strategy for Breaks {
            fn name(&self) -> &str {
                "breaks"
            }
            fn on_candle(&mut self, _: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
                self.bars += 1;
                if self.bars == 2 {
                    self.fault = Some("boom".into());
                }
                vec![Signal::Submit {
                    instrument: c.instrument.clone(),
                    side: bot_core::Side::Buy,
                    size: bot_core::Size::Base(Qty::new(dec!(1))),
                    kind: bot_core::OrderKind::Market,
                }]
            }
            fn on_order(&mut self, _: &mut Context, o: &Order) {
                self.placed.push(o.id.to_string());
            }
            fn fault(&self) -> Option<String> {
                self.fault.clone()
            }
        }
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let mut s = Breaks::default();
        let err = run(&provider, &mut s, Params::default(), &config())
            .await
            .unwrap_err();
        assert!(matches!(&err, EngineError::StrategyFault(r) if r == "boom"));
        assert_eq!(s.placed, vec!["o-1"]);
        assert_eq!(s.bars, 2, "no event after the fault");
    }

    /// A fault in `on_start` stops the run before its signals are routed.
    #[tokio::test]
    async fn a_fault_at_start_routes_nothing() {
        struct BadStart;
        impl Strategy for BadStart {
            fn name(&self) -> &str {
                "bad_start"
            }
            fn on_start(&mut self, ctx: &mut Context) {
                ctx.submit(Signal::Submit {
                    instrument: btcusdt().id.clone(),
                    side: bot_core::Side::Buy,
                    size: bot_core::Size::Base(Qty::new(dec!(1))),
                    kind: bot_core::OrderKind::Market,
                });
            }
            fn on_order(&mut self, _: &mut Context, _: &Order) {
                panic!("an order was routed from a failed strategy");
            }
            fn fault(&self) -> Option<String> {
                Some("bad script".into())
            }
        }
        let provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        let err = run(&provider, &mut BadStart, Params::default(), &config())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::StrategyFault(_)));
    }

    /// buy_and_hold puts 1,000 into 10 BTC at c1's open (100); closes
    /// then fall 100, 90, 80, 70, 60, 50. Kill switch: capital 1,000, 25%
    /// → floor 750 under the 1,000 peak. Equity 900 at c2, 800 at c3, 700
    /// at c4 → tripped: the engine sells the 10 (reduce-only) at c5's open
    /// (60: each bar opens at its own price) and, flat at c5, ends the
    /// run: c6 is never read. Without the
    /// switch the 10 are held to the end.
    #[tokio::test]
    async fn the_kill_switch_closes_everything_and_ends_the_run() {
        let bars = |closes: &[&str]| -> Vec<MarketEvent> {
            closes
                .iter()
                .enumerate()
                .map(|(i, p)| MarketEvent::Candle(candle(i as i64, [p, p, p, p])))
                .collect()
        };
        let events = bars(&["100", "100", "90", "80", "70", "60", "50"]);
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let config = EngineConfig {
            kill_switch: Some(KillSwitch {
                capital: Notional::new(dec!(1000)),
                max_drawdown: dec!(0.25),
            }),
            ..config()
        };
        let mut keep = Keep(Vec::new());
        let r = run_observed(
            &provider,
            s.as_mut(),
            params.clone(),
            &config,
            &mut keep,
            None,
        )
        .await
        .unwrap();
        // The event that ended the run is observed too: its fill (the
        // close-out at c5's open) is in the last snapshot.
        let last = keep.0.last().expect("snapshots");
        assert_eq!((last.events, last.fills), (6, 2));
        assert_eq!(last.new_fills.len(), 1);
        let got: Vec<(i64, bot_core::Side, Qty, Decimal)> = r
            .fills
            .iter()
            .map(|f| (f.ts.as_millis() / HOUR, f.side, f.qty, f.price.get()))
            .collect();
        assert_eq!(
            got,
            vec![
                (1, bot_core::Side::Buy, Qty::new(dec!(10)), dec!(100)),
                (5, bot_core::Side::Sell, Qty::new(dec!(10)), dec!(60)),
            ]
        );
        assert!(r.positions[0].is_flat());
        assert_eq!(r.events, 6, "c6 never read");
        let why = r.killed.expect("tripped");
        assert!(
            why.contains("equity 700") && why.contains("peak 1000"),
            "{why}"
        );

        let (mut s, params) = buy_and_hold("1000");
        let r = run(&provider, s.as_mut(), params, &self::config())
            .await
            .unwrap();
        assert_eq!(r.fills.len(), 1);
        assert_eq!(r.killed, None);
        assert_eq!(r.events, 7);
    }

    /// The peak follows equity up: 1,000 → 10 BTC at 100, closes 100, 150
    /// (equity 1,500: the new peak), 120 (1,200 > 1,125 = 1,500 · 0.75),
    /// 110 (1,100 ≤ 1,125) → tripped at c4, sold at c5's open.
    #[tokio::test]
    async fn the_kill_switch_measures_from_the_highest_equity() {
        let events: Vec<MarketEvent> = ["100", "100", "150", "120", "110", "110", "110"]
            .iter()
            .enumerate()
            .map(|(i, p)| MarketEvent::Candle(candle(i as i64, [p, p, p, p])))
            .collect();
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let config = EngineConfig {
            kill_switch: Some(KillSwitch {
                capital: Notional::new(dec!(1000)),
                max_drawdown: dec!(0.25),
            }),
            ..config()
        };
        let r = run(&provider, s.as_mut(), params, &config).await.unwrap();
        let sells: Vec<i64> = r
            .fills
            .iter()
            .filter(|f| f.side == bot_core::Side::Sell)
            .map(|f| f.ts.as_millis() / HOUR)
            .collect();
        assert_eq!(sells, vec![5]);
        assert!(r.killed.unwrap().contains("peak 1500"));
    }

    /// Emits, at the BTC candle opening at hour n, the signals listed for n.
    struct Scripted(Vec<(i64, Signal)>);
    impl Strategy for Scripted {
        fn name(&self) -> &str {
            "scripted"
        }
        fn on_candle(&mut self, _: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
            if c.instrument != btcusdt().id {
                return vec![];
            }
            let n = c.open_time.as_millis() / HOUR;
            self.0
                .iter()
                .filter(|(k, _)| *k == n)
                .map(|(_, s)| s.clone())
                .collect()
        }
    }

    fn market(id: &InstrumentId, side: bot_core::Side, qty: Decimal) -> Signal {
        Signal::Submit {
            instrument: id.clone(),
            side,
            size: Size::Base(Qty::new(qty)),
            kind: OrderKind::Market,
        }
    }

    /// Flat 1h BTC bars at the given prices, from hour 0.
    fn flat(prices: &[&str]) -> Vec<MarketEvent> {
        prices
            .iter()
            .enumerate()
            .map(|(i, p)| MarketEvent::Candle(candle(i as i64, [p, p, p, p])))
            .collect()
    }

    /// 26 flat bars: 100, 100, 95, then 90 to hour 25 (day 1 starts at
    /// hour 24: that bar closes 24:59:59.999).
    fn falling_day() -> Vec<MarketEvent> {
        let mut prices = vec!["100", "100", "95"];
        prices.extend(std::iter::repeat_n("90", 23));
        flat(&prices)
    }

    fn fills_by_hour(r: &RunReport) -> Vec<(i64, bot_core::Side, Decimal, Decimal)> {
        r.fills
            .iter()
            .map(|f| (f.ts.as_millis() / HOUR, f.side, f.qty.get(), f.price.get()))
            .collect()
    }

    /// Limit 100. Day 0 starts at P&L 0 (hour 0, flat). 10 BTC bought at
    /// hour 1's open (100). P&L at hour 2: 10·95 − 1000 = −50; at hour 3:
    /// −100 = 0 − 100 → reached, measured before the strategy decides: its
    /// buy at hour 3 is refused, its sale of 5 at hour 4 goes (filled at
    /// hour 5's open, 90), its buy at hour 23 (still day 0) is refused.
    /// Day 1 starts from the P&L at hour 23: realized 5·(90 − 100) = −50
    /// plus 5·90 − 500 = −50 → −100; hour 24 is −100 too (> −200), so its
    /// buy goes and fills at hour 25's open.
    #[tokio::test]
    async fn the_daily_loss_limit_refuses_openings_for_the_rest_of_the_day() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let btc = btcusdt().id.clone();
        let (buy, sell) = (bot_core::Side::Buy, bot_core::Side::Sell);
        let mut s = Scripted(vec![
            (0, market(&btc, buy, dec!(10))),
            (3, market(&btc, buy, dec!(1))),
            (4, market(&btc, sell, dec!(5))),
            (23, market(&btc, buy, dec!(1))),
            (24, market(&btc, buy, dec!(1))),
        ]);
        let provider = TestProvider::new(falling_day(), dec!(0), dec!(0));
        let config = EngineConfig {
            daily_loss: Some(DailyLoss {
                limit: Notional::new(dec!(100)),
                flatten: false,
            }),
            ..config()
        };
        let mut keep = Keep(Vec::new());
        let r = run_observed(
            &provider,
            &mut s,
            Params::default(),
            &config,
            &mut keep,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            fills_by_hour(&r),
            vec![
                (1, buy, dec!(10), dec!(100)),
                (5, sell, dec!(5), dec!(90)),
                (25, buy, dec!(1), dec!(90)),
            ]
        );
        let refused: Vec<i64> = r
            .rejections
            .iter()
            .map(|j| (j.at.unwrap().as_millis() + 1) / HOUR - 1)
            .collect();
        assert_eq!(refused, vec![3, 23]);
        assert!(
            r.rejections[0].reason.contains("daily_loss"),
            "{}",
            r.rejections[0].reason
        );
        // The day as snapshots carry it (what the binary saves).
        assert_eq!(
            keep.0[3].daily_loss,
            Some(DayMark {
                day: Timestamp::from_millis(0),
                baseline: Notional::ZERO,
                tripped: true,
            })
        );
        assert_eq!(
            keep.0.last().unwrap().daily_loss,
            Some(DayMark {
                day: Timestamp::from_millis(24 * HOUR),
                baseline: Notional::new(dec!(-100)),
                tripped: false,
            })
        );
        let snap = snapshotter.snapshot().into_vec();
        assert_eq!(counter(&snap, m::DAILY_LOSS, &[]), Some(1));
        assert_eq!(
            counter(
                &snap,
                m::REJECTED,
                &[("source", "risk"), ("code", "daily_loss")]
            ),
            Some(2)
        );
    }

    /// Same day with `flatten`: reached at hour 3, the engine sells the 10
    /// (reduce-only) at hour 4's open (90); the strategy's buy at hour 3 is
    /// refused, its buy on day 1 (baseline: realized −100) fills at hour
    /// 25's open.
    #[tokio::test]
    async fn the_daily_loss_flatten_closes_every_position() {
        let btc = btcusdt().id.clone();
        let (buy, sell) = (bot_core::Side::Buy, bot_core::Side::Sell);
        let mut s = Scripted(vec![
            (0, market(&btc, buy, dec!(10))),
            (3, market(&btc, buy, dec!(1))),
            (24, market(&btc, buy, dec!(1))),
        ]);
        let provider = TestProvider::new(falling_day(), dec!(0), dec!(0));
        let config = EngineConfig {
            daily_loss: Some(DailyLoss {
                limit: Notional::new(dec!(100)),
                flatten: true,
            }),
            ..config()
        };
        let r = run(&provider, &mut s, Params::default(), &config)
            .await
            .unwrap();
        assert_eq!(
            fills_by_hour(&r),
            vec![
                (1, buy, dec!(10), dec!(100)),
                (4, sell, dec!(10), dec!(90)),
                (25, buy, dec!(1), dec!(90)),
            ]
        );
        assert_eq!(r.placed[1].exit.as_deref(), Some("daily loss"));
        assert!(r.placed[1].reduce_only);
        assert_eq!(r.rejections.len(), 1);
    }

    /// A saved day is taken only for the same UTC day: baseline 150 for
    /// day 0 → P&L 0 at hour 0 is 150 down (limit 100): the first buy is
    /// refused. The same mark for the day before is ignored (day 0 starts
    /// at hour 0's P&L) and the buy goes; with the limit off it is ignored
    /// too.
    #[tokio::test]
    async fn a_saved_day_is_resumed_only_on_that_day() {
        let btc = btcusdt().id.clone();
        let mark = |day: i64| DayMark {
            day: Timestamp::from_millis(day),
            baseline: Notional::new(dec!(150)),
            tripped: false,
        };
        let limit = Some(DailyLoss {
            limit: Notional::new(dec!(100)),
            flatten: false,
        });
        let provider = TestProvider::new(flat(&["100", "100", "100"]), dec!(0), dec!(0));
        for (daily_loss, resume, fills) in [
            (limit, mark(0), 0),
            (limit, mark(-24 * HOUR), 1),
            (None, mark(0), 1),
        ] {
            let mut s = Scripted(vec![(0, market(&btc, bot_core::Side::Buy, dec!(1)))]);
            let config = EngineConfig {
                daily_loss,
                daily_resume: Some(resume),
                ..config()
            };
            let r = run(&provider, &mut s, Params::default(), &config)
                .await
                .unwrap();
            assert_eq!(r.fills.len(), fills, "{resume:?}");
        }
    }

    /// Stale limit 2 bars. BTC 1h bars 0..7 at 100, ETH bars 0..2 at 10
    /// (its last closes 02:59:59.999), each hour BTC before ETH. At BTC
    /// bar 1 ETH's newest bar is 1 h old: the ETH buy goes (filled at ETH
    /// bar 2's open, 10). At bar 4 (04:59:59.999) it is exactly 2 h old:
    /// still allowed (placed, never filled). At bar 5 3 h > 2 h: the ETH
    /// buy is refused, the BTC buy goes (filled at bar 6's open, 100) and
    /// the ETH sale (it opens nothing) goes. Off: nothing refused.
    #[tokio::test]
    async fn the_stale_guard_refuses_openings_on_a_coin_whose_bars_stopped() {
        use crate::tests_support::{candle_of, ethusdt};
        let (btc, eth) = (btcusdt().id.clone(), ethusdt().id.clone());
        let mut events = Vec::new();
        for n in 0..7 {
            events.push(MarketEvent::Candle(candle_of(&btc, n, ["100"; 4])));
            if n <= 2 {
                events.push(MarketEvent::Candle(candle_of(&eth, n, ["10"; 4])));
            }
        }
        let mut provider = TestProvider::new(events, dec!(0), dec!(0));
        provider.extra = vec![ethusdt()];
        let (buy, sell) = (bot_core::Side::Buy, bot_core::Side::Sell);
        let script = || {
            Scripted(vec![
                (1, market(&eth, buy, dec!(1))),
                (4, market(&eth, buy, dec!(1))),
                (5, market(&eth, buy, dec!(1))),
                (5, market(&btc, buy, dec!(1))),
                (5, market(&eth, sell, dec!(1))),
            ])
        };
        let base = EngineConfig {
            whitelist: vec![btc.clone(), eth.clone()],
            ..config()
        };
        let guarded = EngineConfig {
            stale_after_bars: Some(2),
            ..base.clone()
        };
        let r = run(&provider, &mut script(), Params::default(), &guarded)
            .await
            .unwrap();
        let fills: Vec<(i64, String, bot_core::Side, Decimal, Decimal)> = r
            .fills
            .iter()
            .map(|f| {
                (
                    f.ts.as_millis() / HOUR,
                    f.instrument.symbol().to_string(),
                    f.side,
                    f.qty.get(),
                    f.price.get(),
                )
            })
            .collect();
        assert_eq!(
            fills,
            vec![
                (2, "ETHUSDT".into(), buy, dec!(1), dec!(10)),
                (6, "BTCUSDT".into(), buy, dec!(1), dec!(100)),
            ]
        );
        assert_eq!(r.rejections.len(), 1, "{:?}", r.rejections);
        let j = &r.rejections[0];
        assert_eq!(j.at, Some(Timestamp::from_millis(6 * HOUR - 1)));
        assert!(j.reason.contains("stale_after_bars"), "{}", j.reason);
        assert!(
            matches!(&j.signal, Signal::Submit { instrument, side: bot_core::Side::Buy, .. } if *instrument == eth)
        );
        assert_eq!(r.placed.len(), 4);

        let r = run(&provider, &mut script(), Params::default(), &base)
            .await
            .unwrap();
        assert!(r.rejections.is_empty(), "{:?}", r.rejections);
        assert_eq!(r.placed.len(), 5);
    }

    /// Correlated groups: BTC 100, ETH 10, SOL 20 (flat 1h bars, hours
    /// 0..5, BTC then ETH then SOL each hour; signals at BTC's bar, when
    /// ETH and SOL are valued at the previous hour's close, the same).
    /// "majors" {BTC, ETH, SOL} cap 600, then "alts" {ETH, SOL} cap 250
    /// (SOL and ETH in both). No bot-wide budget.
    /// - h1: buy 2 BTC (majors 0 + 200), buy 10 ETH (majors 200 routed
    ///   + 100 = 300; alts 100): both placed, filled at h2's opens.
    /// - h3: buy 20 SOL: majors 300 + 400 = 700 > 600, refused naming
    ///   majors; buy 5 SOL: majors 400, alts 100 + 100 = 200: placed
    ///   (filled at SOL's h4 open, 20).
    /// - h4: buy 3 ETH: majors 430, alts 230: placed; buy 3 SOL: majors
    ///   400 + 30 routed + 60 = 490 fits, alts 200 + 30 + 60 = 290 > 250,
    ///   refused naming alts; sell 5 ETH adds nothing: placed. Both ETH
    ///   orders fill at h5's open, 10.
    #[tokio::test]
    async fn correlated_groups_cap_their_members_and_never_a_sale() {
        use crate::tests_support::{candle_of, ethusdt, solusdt};
        let (btc, eth, sol) = (
            btcusdt().id.clone(),
            ethusdt().id.clone(),
            solusdt().id.clone(),
        );
        let mut events = Vec::new();
        for n in 0..6 {
            events.push(MarketEvent::Candle(candle_of(&btc, n, ["100"; 4])));
            events.push(MarketEvent::Candle(candle_of(&eth, n, ["10"; 4])));
            events.push(MarketEvent::Candle(candle_of(&sol, n, ["20"; 4])));
        }
        let mut provider = TestProvider::new(events, dec!(0), dec!(0));
        provider.extra = vec![ethusdt(), solusdt()];
        let (buy, sell) = (bot_core::Side::Buy, bot_core::Side::Sell);
        let mut script = Scripted(vec![
            (1, market(&btc, buy, dec!(2))),
            (1, market(&eth, buy, dec!(10))),
            (3, market(&sol, buy, dec!(20))),
            (3, market(&sol, buy, dec!(5))),
            (4, market(&eth, buy, dec!(3))),
            (4, market(&sol, buy, dec!(3))),
            (4, market(&eth, sell, dec!(5))),
        ]);
        let group = |name: &str, ids: &[&InstrumentId], cap| risk::ExposureGroup {
            name: name.into(),
            instruments: ids.iter().map(|i| (*i).clone()).collect(),
            max_exposure: Notional::new(cap),
        };
        let cfg = EngineConfig {
            whitelist: vec![btc.clone(), eth.clone(), sol.clone()],
            exposure_groups: vec![
                group("majors", &[&btc, &eth, &sol], dec!(600)),
                group("alts", &[&eth, &sol], dec!(250)),
            ],
            ..config()
        };
        let r = run(&provider, &mut script, Params::default(), &cfg)
            .await
            .unwrap();
        let mut fills: Vec<(i64, String, bot_core::Side, Decimal, Decimal)> = r
            .fills
            .iter()
            .map(|f| {
                (
                    f.ts.as_millis() / HOUR,
                    f.instrument.symbol().to_string(),
                    f.side,
                    f.qty.get(),
                    f.price.get(),
                )
            })
            .collect();
        fills.sort_by(|a, b| (a.0, &a.1, a.3).cmp(&(b.0, &b.1, b.3)));
        assert_eq!(
            fills,
            vec![
                (2, "BTCUSDT".into(), buy, dec!(2), dec!(100)),
                (2, "ETHUSDT".into(), buy, dec!(10), dec!(10)),
                (4, "SOLUSDT".into(), buy, dec!(5), dec!(20)),
                (5, "ETHUSDT".into(), buy, dec!(3), dec!(10)),
                (5, "ETHUSDT".into(), sell, dec!(5), dec!(10)),
            ]
        );
        let refused: Vec<(Option<Timestamp>, String)> = r
            .rejections
            .iter()
            .map(|j| (j.at, j.reason.clone()))
            .collect();
        let reason =
            |g: &str| risk::RiskRejection::OverGroupExposure { group: g.into() }.to_string();
        assert_eq!(
            refused,
            vec![
                (Some(Timestamp::from_millis(4 * HOUR - 1)), reason("majors")),
                (Some(Timestamp::from_millis(5 * HOUR - 1)), reason("alts")),
            ]
        );
        // Without the groups every order goes.
        let mut script = Scripted(script.0);
        let open = EngineConfig {
            exposure_groups: Vec::new(),
            ..cfg
        };
        let r = run(&provider, &mut script, Params::default(), &open)
            .await
            .unwrap();
        assert!(r.rejections.is_empty(), "{:?}", r.rejections);
        assert_eq!(r.placed.len(), 7);
    }

    /// Sells 3 then 1 BTC of `btcusdt` at the first candle (any
    /// instrument) opening at `hour`.
    struct Flip {
        hour: i64,
        done: bool,
    }
    impl Strategy for Flip {
        fn name(&self) -> &str {
            "flip"
        }
        fn on_candle(&mut self, _: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
            if self.done || c.open_time.as_millis() / HOUR != self.hour {
                return vec![];
            }
            self.done = true;
            let btc = btcusdt().id.clone();
            vec![
                market(&btc, bot_core::Side::Sell, dec!(3)),
                market(&btc, bot_core::Side::Sell, dec!(1)),
            ]
        }
    }

    /// A BTC perpetual held long 2 (basis 200) under each guard that
    /// refuses opening orders. Selling 3 passes the position (short 1
    /// after): it opens, so the guard refuses it; selling 1 only reduces,
    /// so the guard lets it by (whatever the paper broker then says).
    /// Before the fix only a sell from flat or short counted as opening:
    /// every guard let the flip through.
    #[tokio::test]
    async fn every_opening_guard_refuses_a_sell_that_flips_a_long() {
        use crate::tests_support::{candle_of, ethusdt};
        use bot_core::AssetClass;
        let perp = bot_core::Instrument::new(bot_core::InstrumentSpec {
            class: AssetClass::Perpetual,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let btc = perp.id.clone();
        let long = Position::from_parts(
            btc.clone(),
            Qty::new(dec!(2)),
            Notional::new(dec!(200)),
            Notional::ZERO,
        )
        .unwrap();
        let provider = |events: Vec<MarketEvent>| {
            let mut p = TestProvider::new(events, dec!(0), dec!(0));
            p.instrument = perp.clone();
            p.classes = vec![AssetClass::Perpetual, AssetClass::Spot];
            p.prior = Some(long.clone());
            p.extra = vec![ethusdt()];
            p
        };
        let with = |first: MarketEvent| {
            let mut e = vec![first];
            e.extend(flat_bars(0, 3));
            e
        };
        // Daily loss 10: 2 × 94 − 200 = −12 at hour 2 → tripped.
        let falling = flat(&["100", "100", "94", "94", "94"]);
        // Stale 2 bars: BTC bars stop after hour 2, ETH's go on; at ETH's
        // hour-5 bar BTC's newest is 3 h old.
        let mut stopped = Vec::new();
        for n in 0..6 {
            if n <= 2 {
                stopped.push(MarketEvent::Candle(candle_of(&btc, n, ["100"; 4])));
            }
            stopped.push(MarketEvent::Candle(candle_of(&ethusdt().id, n, ["10"; 4])));
        }
        let base = EngineConfig {
            whitelist: vec![btc.clone(), ethusdt().id.clone()],
            ..config()
        };
        let cases: Vec<(&str, Vec<MarketEvent>, EngineConfig, i64)> = vec![
            (
                "delisting",
                with(delisting(Some(100 * HOUR), 0)),
                base.clone(),
                1,
            ),
            ("bankruptcy", with(filing(&["1.03"], 0)), base.clone(), 1),
            ("peg", with(depeg("USDT", true, 0)), base.clone(), 1),
            (
                "daily_loss",
                falling,
                EngineConfig {
                    daily_loss: Some(DailyLoss {
                        limit: Notional::new(dec!(10)),
                        flatten: false,
                    }),
                    ..base.clone()
                },
                3,
            ),
            (
                "stale_after_bars",
                stopped,
                EngineConfig {
                    stale_after_bars: Some(2),
                    ..base.clone()
                },
                5,
            ),
        ];
        for (code, events, config, hour) in cases {
            let mut s = Flip { hour, done: false };
            let r = run(&provider(events), &mut s, Params::default(), &config)
                .await
                .unwrap();
            let qty = |j: &Rejection| match &j.signal {
                Signal::Submit {
                    size: Size::Base(q),
                    ..
                } => q.get(),
                _ => Decimal::ZERO,
            };
            let flip: Vec<&Rejection> = r.rejections.iter().filter(|j| qty(j) == dec!(3)).collect();
            assert_eq!(flip.len(), 1, "{code}: {:?}", r.rejections);
            assert!(flip[0].reason.contains(code), "{code}: {}", flip[0].reason);
            assert!(
                r.rejections
                    .iter()
                    .filter(|j| qty(j) == dec!(1))
                    .all(|j| !j.reason.contains(code)),
                "{code}: {:?}",
                r.rejections
            );
        }
    }

    fn delisting(at: Option<i64>, ts: i64) -> MarketEvent {
        MarketEvent::Delisting {
            instrument: btcusdt().id.clone(),
            at: at.map(Timestamp::from_millis),
            ts: Timestamp::from_millis(ts),
        }
    }

    fn flat_bars(from: i64, to: i64) -> Vec<MarketEvent> {
        (from..to)
            .map(|i| MarketEvent::Candle(candle(i, ["100", "100", "100", "100"])))
            .collect()
    }

    /// Announced before the first candle: buy_and_hold's buy is refused,
    /// not fatal, and says why.
    #[tokio::test]
    async fn no_new_buys_once_a_delisting_is_announced() {
        let mut events = vec![delisting(Some(100 * HOUR), 0)];
        events.extend(flat_bars(0, 3));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let r = run(&provider, s.as_mut(), params, &config()).await.unwrap();
        assert!(r.fills.is_empty());
        assert_eq!(r.rejections.len(), 1);
        assert!(
            r.rejections[0].reason.contains("delisting"),
            "{:?}",
            r.rejections
        );

        // Withdrawn before the first candle: the buy goes through.
        let mut events = vec![delisting(Some(100 * HOUR), 0), delisting(None, 0)];
        events.extend(flat_bars(0, 3));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let r = run(&provider, s.as_mut(), params, &config()).await.unwrap();
        assert_eq!(r.fills.len(), 1);
    }

    /// buy_and_hold bought 10 BTC at c1's open (no fees). Delisting
    /// announced after c1, at 5h, exit lead 2h: from 3h on the engine
    /// sells. c2 closes at 3h - 1 ms (too early); c3 at 4h - 1 ms sells 10,
    /// filled at c4's open, before the delisting. buy_and_hold never sells:
    /// the engine did.
    #[tokio::test]
    async fn the_engine_sells_before_the_delisting() {
        let mut events = flat_bars(0, 2);
        events.push(delisting(Some(5 * HOUR), 2 * HOUR - 1));
        events.extend(flat_bars(2, 6));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let config = EngineConfig {
            delist_exit: Duration::from_secs(2 * 3600),
            ..config()
        };
        let r = run(&provider, s.as_mut(), params, &config).await.unwrap();
        let got: Vec<(i64, bot_core::Side, Qty)> = r
            .fills
            .iter()
            .map(|f| (f.ts.as_millis() / HOUR, f.side, f.qty))
            .collect();
        assert_eq!(
            got,
            vec![
                (1, bot_core::Side::Buy, Qty::new(dec!(10))),
                (4, bot_core::Side::Sell, Qty::new(dec!(10))),
            ]
        );
        assert!(r.positions[0].is_flat());
        assert!(r.rejections.is_empty(), "{:?}", r.rejections);
        // The report tells the strategy's buy from the engine's exit.
        let placed: Vec<(&str, Option<&str>, bool)> = r
            .placed
            .iter()
            .map(|p| (p.id.as_str(), p.exit.as_deref(), p.reduce_only))
            .collect();
        assert_eq!(
            placed,
            vec![("o-1", None, false), ("o-2", Some("delisting exit"), true)]
        );
        assert_eq!(r.fills[1].order_id.as_str(), "o-2");
    }

    /// Announced too late to sell in time: lead 1h, delisting at 5h, the
    /// exit's one chance is c4 (closes 5h - 1 ms); its sell would fill at
    /// c5's open, but by then the venue has delisted the coin and cancels
    /// it. After 5h the engine sends nothing more (no refusal each event):
    /// the holding is stuck, as it would be live.
    #[tokio::test]
    async fn after_the_delisting_the_engine_stops_trying() {
        let mut events = flat_bars(0, 4);
        events.push(delisting(Some(5 * HOUR), 4 * HOUR - 1));
        events.extend(flat_bars(4, 9));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let config = EngineConfig {
            delist_exit: Duration::from_secs(3600),
            ..config()
        };
        let r = run(&provider, s.as_mut(), params, &config).await.unwrap();
        assert_eq!(r.fills.len(), 1, "only the buy");
        assert_eq!(r.positions[0].qty(), Qty::new(dec!(10)));
        assert!(r.rejections.is_empty(), "{:?}", r.rejections);
    }

    /// Halted before the first candle: buy_and_hold's buy is refused
    /// (not fatal); once trading resumes a later strategy's buy goes
    /// through.
    #[tokio::test]
    async fn no_orders_while_halted() {
        let halt = |trading: bool, ts: i64| MarketEvent::TradingStatus {
            instrument: btcusdt().id.clone(),
            trading,
            ts: Timestamp::from_millis(ts),
        };
        let mut events = vec![halt(false, 0)];
        events.extend(flat_bars(0, 3));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let r = run(&provider, s.as_mut(), params, &config()).await.unwrap();
        assert!(r.fills.is_empty());
        assert!(
            r.rejections[0].reason.contains("halted"),
            "{:?}",
            r.rejections
        );

        let mut events = vec![halt(false, 0), halt(true, 0)];
        events.extend(flat_bars(0, 3));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let r = run(&provider, s.as_mut(), params, &config()).await.unwrap();
        assert_eq!(r.fills.len(), 1);
    }

    fn filing(items: &[&str], known: i64) -> MarketEvent {
        MarketEvent::Filing(
            bot_core::Filing::new(bot_core::FilingSpec {
                instrument: btcusdt().id.clone(),
                form: "8-K".into(),
                items: items.iter().map(|s| (*s).to_owned()).collect(),
                accession: "0001193125-23-111754".into(),
                accepted_at: Timestamp::from_millis(known),
                known_at: Timestamp::from_millis(known),
            })
            .unwrap(),
        )
    }

    /// Market orders of 1 BTC at the candles opening at the given hours.
    struct Plan(Vec<(i64, Side)>);
    impl Strategy for Plan {
        fn name(&self) -> &str {
            "plan"
        }
        fn on_candle(&mut self, _: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
            let hour = c.open_time.as_millis() / HOUR;
            self.0
                .iter()
                .filter(|(h, _)| *h == hour)
                .map(|(_, side)| Signal::Submit {
                    instrument: c.instrument.clone(),
                    side: *side,
                    size: Size::Base(bot_core::Qty::new(dec!(1))),
                    kind: OrderKind::Market,
                })
                .collect()
        }
    }

    /// (hour of fill, side) of a run's fills, and its refusals' reasons.
    fn outcome(r: &RunReport) -> (Vec<(i64, Side)>, Vec<String>) {
        (
            r.fills
                .iter()
                .map(|f| (f.ts.as_millis() / HOUR, f.side))
                .collect(),
            r.rejections.iter().map(|x| x.reason.clone()).collect(),
        )
    }

    /// Bought at c0 (filled at c1's open, 1h); the 8-K with item 1.03 is
    /// known at 2h, between c1 and c2. The sell decided at c3 (fills at
    /// c4's open, 4h) goes through; the buy decided at c5 is refused as
    /// opening; a plain 8-K (item 2.02) refuses nothing.
    #[tokio::test]
    async fn a_bankruptcy_filing_refuses_buys_and_lets_sells_through() {
        let plan = || Plan(vec![(0, Side::Buy), (3, Side::Sell), (5, Side::Buy)]);
        let events = |items: &[&str]| {
            let mut e = flat_bars(0, 2);
            e.push(filing(items, 2 * HOUR));
            e.extend(flat_bars(2, 8));
            e
        };
        let provider = TestProvider::new(events(&["1.03", "9.01"]), dec!(0), dec!(0));
        let r = run(&provider, &mut plan(), Params::default(), &config())
            .await
            .unwrap();
        let (fills, refused) = outcome(&r);
        assert_eq!(fills, vec![(1, Side::Buy), (4, Side::Sell)]);
        assert_eq!(refused.len(), 1);
        assert!(refused[0].contains("bankruptcy"), "{refused:?}");

        let provider = TestProvider::new(events(&["2.02", "9.01"]), dec!(0), dec!(0));
        let r = run(&provider, &mut plan(), Params::default(), &config())
            .await
            .unwrap();
        assert_eq!(
            outcome(&r).0,
            vec![(1, Side::Buy), (4, Side::Sell), (6, Side::Buy)]
        );
    }

    /// A 1.03 known at 0 with a 2h window: the buy decided at c1 (closes
    /// 2h − 1 ms, 1 ms inside it) is refused, the one at c2 (3h − 1 ms)
    /// fills at c3's open.
    #[tokio::test]
    async fn the_filing_gate_ends_with_its_window() {
        let mut events = vec![filing(&["1.03"], 0)];
        events.extend(flat_bars(0, 5));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let config = EngineConfig {
            filings: FilingGate {
                window: Duration::from_secs(2 * 3600),
                ..FilingGate::default()
            },
            ..config()
        };
        let mut plan = Plan(vec![(1, Side::Buy), (2, Side::Buy)]);
        let r = run(&provider, &mut plan, Params::default(), &config)
            .await
            .unwrap();
        let (fills, refused) = outcome(&r);
        assert_eq!(fills, vec![(3, Side::Buy)]);
        assert_eq!(refused.len(), 1);
    }

    /// Item 3.01 refuses opening orders by default, and nothing once
    /// `listing_notice` is off; it never forces an exit.
    #[tokio::test]
    async fn a_listing_notice_refuses_buys_unless_switched_off() {
        let mut events = vec![filing(&["3.01", "7.01"], 0)];
        events.extend(flat_bars(0, 3));
        let provider = TestProvider::new(events.clone(), dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let on = EngineConfig {
            filings: FilingGate {
                listing_notice: true,
                ..FilingGate::default()
            },
            ..config()
        };
        let r = run(&provider, s.as_mut(), params, &on).await.unwrap();
        assert!(r.fills.is_empty());
        assert!(
            r.rejections[0].reason.contains("3.01"),
            "{:?}",
            r.rejections
        );

        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let config = EngineConfig {
            filings: FilingGate {
                listing_notice: false,
                exit_on_bankruptcy: true,
                ..FilingGate::default()
            },
            ..config()
        };
        let r = run(&provider, s.as_mut(), params, &config).await.unwrap();
        assert_eq!(outcome(&r), (vec![(1, Side::Buy)], vec![]));
    }

    /// buy_and_hold bought 10 BTC at c1's open; the 1.03 is known at 2h.
    /// With `exit_on_bankruptcy` the engine sells on that event (created
    /// at 2h, so not on c2, which opens at exactly 2h): filled at c3's
    /// open. Off (the default), the holding stays.
    #[tokio::test]
    async fn the_bankruptcy_exit_closes_the_position_when_asked() {
        let events = || {
            let mut e = flat_bars(0, 2);
            e.push(filing(&["1.03"], 2 * HOUR));
            e.extend(flat_bars(2, 6));
            e
        };
        let provider = TestProvider::new(events(), dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let exit = EngineConfig {
            filings: FilingGate {
                exit_on_bankruptcy: true,
                ..FilingGate::default()
            },
            ..config()
        };
        let r = run(&provider, s.as_mut(), params, &exit).await.unwrap();
        let got: Vec<(i64, Side, Qty)> = r
            .fills
            .iter()
            .map(|f| (f.ts.as_millis() / HOUR, f.side, f.qty))
            .collect();
        assert_eq!(
            got,
            vec![
                (1, Side::Buy, Qty::new(dec!(10))),
                (3, Side::Sell, Qty::new(dec!(10))),
            ]
        );
        assert!(r.positions[0].is_flat());
        assert!(r.rejections.is_empty(), "{:?}", r.rejections);

        let provider = TestProvider::new(events(), dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let r = run(&provider, s.as_mut(), params, &config()).await.unwrap();
        assert_eq!(r.positions[0].qty(), Qty::new(dec!(10)));
    }

    fn depeg(asset: &str, depegged: bool, ts: i64) -> MarketEvent {
        MarketEvent::Depeg {
            asset: bot_core::Asset::new(asset).unwrap(),
            depegged,
            price: bot_core::Price::new(dec!(0.95)),
            ts: Timestamp::from_millis(ts),
        }
    }

    /// USDT off its peg from 0: buys of BTCUSDT refused until it holds
    /// again (at 2h), then the next buy fills. A USDC depeg refuses
    /// nothing here.
    #[tokio::test]
    async fn a_depegged_quote_refuses_buys_until_it_holds() {
        let mut events = vec![depeg("USDC", true, 0), depeg("USDT", true, 0)];
        events.extend(flat_bars(0, 2));
        events.push(depeg("USDT", false, 2 * HOUR));
        events.extend(flat_bars(2, 5));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let mut plan = Plan(vec![(0, Side::Buy), (1, Side::Buy), (2, Side::Buy)]);
        let r = run(&provider, &mut plan, Params::default(), &config())
            .await
            .unwrap();
        let (fills, refused) = outcome(&r);
        assert_eq!(fills, vec![(3, Side::Buy)]);
        assert_eq!(refused.len(), 2);
        assert!(refused[0].contains("peg"), "{refused:?}");
    }

    /// With `DepegGate::exit` a held BTCUSDT is closed once USDT depegs
    /// (known at 2h → sold at c3's open), as the bankruptcy exit does.
    #[tokio::test]
    async fn the_depeg_exit_closes_positions_in_that_quote() {
        let mut events = flat_bars(0, 2);
        events.push(depeg("USDT", true, 2 * HOUR));
        events.extend(flat_bars(2, 5));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let config = EngineConfig {
            depeg: DepegGate {
                refuse: true,
                exit: true,
                exit_to: None,
            },
            ..config()
        };
        let r = run(&provider, s.as_mut(), params, &config).await.unwrap();
        assert_eq!(outcome(&r), (vec![(1, Side::Buy), (3, Side::Sell)], vec![]));
        assert!(r.positions[0].is_flat());
    }

    /// BTC bars (open, all four prices) by hour 0..=3: 100, 100, 105, 110;
    /// USDC bars 1, 1, 1, 1, 1.01 (hours 0..=4); USDT depegs at 2h.
    fn depeg_exit_events(usdc_depegged: bool) -> Vec<MarketEvent> {
        let usdc = crate::tests_support::usdcusdt().id.clone();
        let btc = ["100", "100", "105", "110"];
        let mut events = Vec::new();
        for (i, b) in btc.iter().enumerate() {
            let i = i as i64;
            if i == 2 {
                if usdc_depegged {
                    events.push(depeg("USDC", true, 2 * HOUR));
                }
                events.push(depeg("USDT", true, 2 * HOUR));
            }
            events.push(MarketEvent::Candle(candle(i, [b, b, b, b])));
            let u = "1";
            events.push(MarketEvent::Candle(crate::tests_support::candle_of(
                &usdc,
                i,
                [u, u, u, u],
            )));
        }
        let u = "1.01";
        events.push(MarketEvent::Candle(crate::tests_support::candle_of(
            &usdc,
            4,
            [u, u, u, u],
        )));
        events
    }

    fn depeg_exit_run(events: Vec<MarketEvent>) -> (TestProvider, EngineConfig) {
        let usdc = crate::tests_support::usdcusdt();
        let mut provider = TestProvider::new(events, dec!(0), dec!(0));
        provider.extra = vec![usdc.clone()];
        provider.cash = Some(dec!(1000));
        let config = EngineConfig {
            whitelist: vec![btcusdt().id.clone(), usdc.id.clone()],
            depeg: DepegGate {
                refuse: true,
                exit: true,
                exit_to: Some(usdc.id.clone()),
            },
            ..config()
        };
        (provider, config)
    }

    /// 1000 USDT. Buy 1 BTC at c0 → filled at c1's open 100: 900 left.
    /// USDT depegs at 2h: the depeg exit sells the BTC (decided at 2h,
    /// filled at c3's open 110: 1010), never the USDC pair. Once BTC is
    /// flat, at c3 the engine buys USDCUSDT with all 1010 spendable
    /// (decided at c3's close, filled at c4's open 1.01: 1010 / 1.01 =
    /// 1000 USDC, cash 0). The spell held 900 USDT at the depeg, 0 at
    /// the end; the last snapshot shows USDT off its peg, cash 0, 1010 of
    /// positions quoted in it (1000 USDC at 1.01).
    #[tokio::test]
    async fn the_depeg_exit_buys_the_exit_stablecoin_with_the_freed_quote() {
        struct Last(Option<Snapshot>);
        impl Observer for Last {
            fn on_snapshot(&mut self, s: &Snapshot) {
                self.0 = Some(s.clone());
            }
        }
        let (provider, config) = depeg_exit_run(depeg_exit_events(false));
        let btc = btcusdt().id.clone();
        let usdc = crate::tests_support::usdcusdt().id.clone();
        let mut s = Scripted(vec![(0, market(&btc, Side::Buy, dec!(1)))]);
        let mut last = Last(None);
        let r = run_observed(
            &provider,
            &mut s,
            Params::default(),
            &config,
            &mut last,
            None,
        )
        .await
        .unwrap();
        let fills: Vec<_> = r
            .fills
            .iter()
            .map(|f| {
                (
                    f.ts.as_millis() / HOUR,
                    f.instrument.clone(),
                    f.side,
                    f.qty.get(),
                    f.price.get(),
                )
            })
            .collect();
        assert_eq!(
            fills,
            vec![
                (1, btc.clone(), Side::Buy, dec!(1), dec!(100)),
                (3, btc.clone(), Side::Sell, dec!(1), dec!(110)),
                (4, usdc.clone(), Side::Buy, dec!(1000), dec!(1.01)),
            ]
        );
        assert!(r.rejections.is_empty(), "{:?}", r.rejections);
        assert_eq!(r.placed.last().unwrap().exit.as_deref(), Some("depeg exit"));
        let usdt = Asset::new("USDT").unwrap();
        assert_eq!(
            r.depegs,
            vec![DepegSpell {
                asset: usdt.clone(),
                from: Timestamp::from_millis(2 * HOUR),
                to: None,
                held_at_start: Some(Notional::new(dec!(900))),
                held_at_end: Some(Notional::ZERO),
            }]
        );
        assert_eq!(
            last.0.unwrap().quote_exposure,
            vec![QuoteExposure {
                asset: usdt,
                depegged: true,
                cash: Some(Notional::ZERO),
                quoted_positions: Notional::new(dec!(1010)),
            }]
        );
    }

    /// The same with USDC off its peg too: BTC still sold, but no USDC
    /// bought; the refusal says why.
    #[tokio::test]
    async fn the_depeg_exit_buys_no_stablecoin_that_is_off_its_peg_too() {
        let (provider, config) = depeg_exit_run(depeg_exit_events(true));
        let btc = btcusdt().id.clone();
        let mut s = Scripted(vec![(0, market(&btc, Side::Buy, dec!(1)))]);
        let r = run(&provider, &mut s, Params::default(), &config)
            .await
            .unwrap();
        assert_eq!(outcome(&r).0, vec![(1, Side::Buy), (3, Side::Sell)]);
        assert_eq!(r.rejections.len(), 1);
        assert!(
            r.rejections[0].reason.contains("USDC is off its peg too"),
            "{:?}",
            r.rejections
        );
    }

    /// A series value reaches `ctx.indicator` at the event's time (when it
    /// became known), not before: the candle closing before it sees
    /// nothing, the two after it see the value; no broker fill comes of it.
    #[tokio::test]
    async fn an_indicator_is_seen_from_when_it_became_known() {
        #[derive(Default)]
        struct Reads(Vec<Option<Decimal>>);
        impl Strategy for Reads {
            fn name(&self) -> &str {
                "reads"
            }
            fn on_candle(&mut self, ctx: &mut Context, _: &bot_core::Candle) -> Vec<Signal> {
                let vix = "vix".parse().unwrap();
                self.0.push(ctx.indicator(&vix).map(|v| v.value));
                Vec::new()
            }
        }
        let mut events = flat_bars(0, 1);
        events.push(MarketEvent::Indicator(
            bot_core::IndicatorValue::new(bot_core::IndicatorSpec {
                series: "vix".parse().unwrap(),
                day: Timestamp::from_millis(-86_400_000),
                value: dec!(21.67),
                known_at: Timestamp::from_millis(HOUR + HOUR / 2),
            })
            .unwrap(),
        ));
        events.extend(flat_bars(1, 3));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let mut s = Reads::default();
        let r = run(&provider, &mut s, Params::default(), &config())
            .await
            .unwrap();
        assert!(r.fills.is_empty());
        assert_eq!(s.0, vec![None, Some(dec!(21.67)), Some(dec!(21.67))]);
    }

    /// The snapshot shows the newest value of each series the strategy
    /// knows, ordered by series: none before the first, then the revised
    /// one once vix's later day arrives.
    #[tokio::test]
    async fn snapshots_carry_the_newest_indicators() {
        let value = |series: &str, day: i64, v: Decimal, known: i64| {
            MarketEvent::Indicator(
                bot_core::IndicatorValue::new(bot_core::IndicatorSpec {
                    series: series.parse().unwrap(),
                    day: Timestamp::from_millis(day * 86_400_000),
                    value: v,
                    known_at: Timestamp::from_millis(known),
                })
                .unwrap(),
            )
        };
        let mut events = flat_bars(0, 1);
        events.push(value("vix", -3, dec!(20), HOUR + 1));
        events.push(value("sp500", -3, dec!(7400), HOUR + 2));
        events.push(value("vix", -2, dec!(22.5), HOUR + 3));
        events.extend(flat_bars(1, 2));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let mut keep = Keep(Vec::new());
        let (mut s, params) = buy_and_hold("1000");
        run_observed(&provider, s.as_mut(), params, &config(), &mut keep, None)
            .await
            .unwrap();
        let shown = |s: &Snapshot| -> Vec<(String, Decimal)> {
            s.indicators
                .iter()
                .map(|v| (v.series.to_string(), v.value))
                .collect()
        };
        assert_eq!(shown(&keep.0[0]), vec![]);
        assert_eq!(shown(&keep.0[1]), vec![("vix".into(), dec!(20))]);
        assert_eq!(
            shown(keep.0.last().unwrap()),
            vec![("sp500".into(), dec!(7400)), ("vix".into(), dec!(22.5))]
        );
    }

    /// A market closed for the session isn't a halt: buy_and_hold's buy
    /// goes out while closed and fills (the venue fills it at the open, as
    /// the paper broker fills at the next bar's open), no rejection.
    #[tokio::test]
    async fn orders_go_out_while_the_market_is_closed() {
        let mut events = vec![MarketEvent::MarketSession {
            instrument: btcusdt().id.clone(),
            open: false,
            ts: Timestamp::from_millis(0),
        }];
        events.extend(flat_bars(0, 3));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let (mut s, params) = buy_and_hold("1000");
        let r = run(&provider, s.as_mut(), params, &config()).await.unwrap();
        assert!(r.rejections.is_empty(), "{:?}", r.rejections);
        assert_eq!(r.fills.len(), 1);
    }

    /// A resting limit buy (far below the market, never fills) on an
    /// instrument entering its exit window is cancelled by the engine; with
    /// nothing held there is nothing to sell.
    #[tokio::test]
    async fn the_exit_cancels_working_orders_first() {
        struct Rests(bool);
        impl Strategy for Rests {
            fn name(&self) -> &str {
                "rests"
            }
            fn on_candle(&mut self, _: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
                if std::mem::replace(&mut self.0, true) {
                    return Vec::new();
                }
                vec![Signal::Submit {
                    instrument: c.instrument.clone(),
                    side: bot_core::Side::Buy,
                    size: bot_core::Size::Base(Qty::new(dec!(1))),
                    kind: bot_core::OrderKind::Limit {
                        price: Price::new(dec!(50)),
                        tif: bot_core::TimeInForce::Gtc,
                    },
                }]
            }
        }
        struct LastOpen(usize);
        impl Observer for LastOpen {
            fn on_snapshot(&mut self, s: &Snapshot) {
                self.0 = s.open_orders.len();
            }
        }
        let mut events = flat_bars(0, 2);
        events.push(delisting(Some(4 * HOUR), 2 * HOUR - 1));
        events.extend(flat_bars(2, 4));
        let provider = TestProvider::new(events, dec!(0), dec!(0));
        let config = EngineConfig {
            delist_exit: Duration::from_secs(2 * 3600),
            ..config()
        };
        let mut seen = LastOpen(99);
        run_observed(
            &provider,
            &mut Rests(false),
            Params::default(),
            &config,
            &mut seen,
            None,
        )
        .await
        .unwrap();
        assert_eq!(seen.0, 0, "the resting buy was cancelled");
    }

    /// An order the venue hasn't confirmed cancelled yet leaves
    /// `open_orders` at once but shows in `cancelling_orders`, so a
    /// strategy can tell a fill may still come.
    #[tokio::test]
    async fn strategy_sees_orders_still_being_cancelled() {
        #[derive(Default)]
        struct Watcher {
            seen: Vec<(usize, Vec<String>)>,
        }
        impl Strategy for Watcher {
            fn name(&self) -> &str {
                "watcher"
            }
            fn on_candle(&mut self, ctx: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
                let open: Vec<_> = ctx
                    .open_orders(&c.instrument)
                    .map(|o| o.id.clone())
                    .collect();
                let cancelling = ctx
                    .cancelling_orders(&c.instrument)
                    .map(|o| o.id.to_string())
                    .collect();
                self.seen.push((open.len(), cancelling));
                match self.seen.len() {
                    1 => vec![Signal::Submit {
                        instrument: c.instrument.clone(),
                        side: bot_core::Side::Buy,
                        size: bot_core::Size::Base(Qty::new(dec!(1))),
                        kind: bot_core::OrderKind::Limit {
                            price: Price::new(dec!(50)),
                            tif: bot_core::TimeInForce::Gtc,
                        },
                    }],
                    2 => open.into_iter().map(Signal::Cancel).collect(),
                    _ => Vec::new(),
                }
            }
        }
        let mut provider = TestProvider::new(three_candles(), dec!(0), dec!(0));
        provider.slow_cancel = true;
        let mut s = Watcher::default();
        run(&provider, &mut s, Params::default(), &config())
            .await
            .unwrap();
        assert_eq!(
            s.seen,
            vec![(0, vec![]), (1, vec![]), (0, vec!["o-1".to_owned()])]
        );
    }
}
