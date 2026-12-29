//! Why a run decided what it did (`trade-bot replay`): the engine loop run
//! over a stretch of cached history with a recording wrapper around the
//! strategy, and the decisions it made compared with what a run's books
//! recorded.
//!
//! [`explain`] runs the shared loop (`engine::run`, invariant 3) on any
//! provider and keeps one [`Step`] per event time from `from` on: the
//! events, the fills delivered before the strategy ran, the strategy's
//! view (each position, working orders, newest indicator values, the
//! lines it draws from its history via `Strategy::overlay`), every signal
//! it routed, and what risk and the broker made of each: the order sent
//! with how it was sized, or the refusal with its reason. The wrapper only
//! reads: every hook is forwarded unchanged, so the decisions are the ones
//! the unwrapped strategy makes (as `check_lookahead`'s recorder).
//!
//! [`compare`] holds a trace against a run's books (orders journal, trades)
//! over the trace's span and says, item by item, what it reproduced and
//! where they part: an order the books hold that the replay didn't decide,
//! one the replay decided that the books don't hold, fills that differ.
//! Fills come from the paper fill model, so a venue's fill (its price, its
//! parts, its time) is expected to differ from the model's even when the
//! decision is the same: a decision and its fill are judged apart.

use bot_core::{
    Fee, Fill, IndicatorValue, Instrument, InstrumentId, MarketEvent, Notional, Order, OrderKind,
    Position, Price, Qty, Side, Signal, Size, Timestamp,
};
use engine::{EngineConfig, EngineError, RunReport};
use exchange::Provider;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use strategy::{Context, Params, Strategy, StrategyError, driver};

/// A line the strategy draws (`Strategy::overlay`) on one instrument, from
/// its history as of the step: the values it decides by (an SMA and its
/// band, an RSI).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Line {
    pub instrument: InstrumentId,
    pub name: String,
    pub value: bot_core::Decimal,
}

/// An order the broker accepted, with what risk sized it from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Decided {
    pub order: Order,
    /// The instrument's last close when it was decided (`None`: no candle
    /// yet).
    pub last_close: Option<Price>,
    /// A market order's reference: the last close rounded to tick against
    /// the trader (`Instrument::market_price`), the price risk sized and
    /// checked it at. `None` for orders with their own price.
    pub reference: Option<Price>,
    /// A quote-budget market buy: the units the budget buys at the
    /// reference (lot-rounded). The broker sizes it again at the fill
    /// price, so the fill may differ.
    pub units_at_reference: Option<Qty>,
}

/// A routed signal that didn't become an order, and why (risk's
/// rejection or the broker's refusal, as the strategy's `on_rejected`
/// heard it).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub signal: Signal,
    pub reason: String,
}

/// Everything the replay saw at one event time (module docs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Step {
    /// The event time: a candle's close time.
    pub at: Timestamp,
    /// The events at this time (backfill excluded).
    pub events: Vec<MarketEvent>,
    /// Fills settled against these events, delivered before the strategy
    /// decided (orders from earlier steps).
    pub fills: Vec<Fill>,
    /// The strategy's position per instrument when it decided.
    pub positions: Vec<Position>,
    /// Orders working when it decided.
    pub open_orders: Vec<Order>,
    /// Newest value per market-wide series it could read.
    pub indicators: Vec<IndicatorValue>,
    /// Lines the strategy draws from its history (`Strategy::overlay`),
    /// for each instrument that had a candle at this time.
    pub lines: Vec<Line>,
    /// Fixed levels its oscillator panes compare with (RSI 30 / 70).
    pub levels: Vec<(String, bot_core::Decimal)>,
    /// Every signal routed at this time, in routing order.
    pub signals: Vec<Signal>,
    pub orders: Vec<Decided>,
    pub refused: Vec<Refusal>,
}

impl Step {
    fn new(at: Timestamp) -> Self {
        Self {
            at,
            events: Vec::new(),
            fills: Vec::new(),
            positions: Vec::new(),
            open_orders: Vec::new(),
            indicators: Vec::new(),
            lines: Vec::new(),
            levels: Vec::new(),
            signals: Vec::new(),
            orders: Vec::new(),
            refused: Vec::new(),
        }
    }

    /// Whether the strategy did anything here, or anything happened to it.
    pub fn eventful(&self) -> bool {
        !(self.fills.is_empty()
            && self.signals.is_empty()
            && self.orders.is_empty()
            && self.refused.is_empty())
    }
}

/// A replayed stretch of a run.
#[derive(Clone, Debug)]
pub struct Trace {
    /// One per event time from the start asked for, in time order.
    pub steps: Vec<Step>,
    /// The whole run's report (warm-up and earlier steps included).
    pub run: RunReport,
    pub instruments: Vec<Instrument>,
}

impl Trace {
    /// Every order decided in the trace, in decision order.
    pub fn orders(&self) -> impl Iterator<Item = &Decided> {
        self.steps.iter().flat_map(|s| &s.orders)
    }

    /// Every fill in the trace, in execution order.
    pub fn fills(&self) -> impl Iterator<Item = &Fill> {
        self.steps.iter().flat_map(|s| &s.fills)
    }

    /// The step at `at`, else the last before it.
    pub fn step_at(&self, at: Timestamp) -> Option<&Step> {
        self.steps.iter().rev().find(|s| s.at <= at)
    }
}

/// What the recorder writes into, shared with [`explain`].
#[derive(Default)]
struct Log {
    steps: Vec<Step>,
    /// Fills delivered since the last `on_event` (`on_fill` runs before
    /// the event's time is set).
    fills: Vec<Fill>,
}

/// Wraps the strategy, recording its view and decisions; forwards every
/// hook unchanged.
struct Recorder {
    inner: Box<dyn Strategy>,
    log: Arc<Mutex<Log>>,
    from: Timestamp,
    levels: Vec<(String, bot_core::Decimal)>,
}

impl Recorder {
    /// The step for `ctx`'s current time, created on first use; `None`
    /// before the window or for an unset clock.
    fn with_step(&self, ctx: &Context, f: impl FnOnce(&mut Step)) {
        let Some(at) = ctx.now().filter(|t| *t >= self.from) else {
            return;
        };
        let Ok(mut log) = self.log.lock() else {
            return;
        };
        if log.steps.last().is_none_or(|s| s.at != at) {
            log.steps.push(Step::new(at));
        }
        if let Some(step) = log.steps.last_mut() {
            f(step);
        }
    }
}

/// Explains `order` as risk sized it, from the strategy's view `ctx`.
fn decided(ctx: &Context, order: &Order) -> Decided {
    let last_close = ctx.last_candle(&order.instrument).map(|c| c.close);
    let instrument = ctx.instrument(&order.instrument);
    let reference = match (order.kind, instrument, last_close) {
        (OrderKind::Market, Some(i), Some(c)) => i.market_price(c, order.side).ok(),
        _ => None,
    };
    let units_at_reference = match (order.size, instrument, reference) {
        (Size::Quote(budget), Some(i), Some(p)) => {
            i.qty_for(budget, p).ok().map(|q| i.round_qty(q))
        }
        _ => None,
    };
    Decided {
        order: order.clone(),
        last_close,
        reference,
        units_at_reference,
    }
}

impl Strategy for Recorder {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn on_start(&mut self, ctx: &mut Context) {
        self.inner.on_start(ctx);
    }
    fn save_state(&self) -> Option<serde_json::Value> {
        self.inner.save_state()
    }
    fn restore_state(
        &mut self,
        state: serde_json::Value,
        ctx: &Context,
    ) -> Result<(), StrategyError> {
        self.inner.restore_state(state, ctx)
    }
    fn on_event(&mut self, ctx: &mut Context, e: &MarketEvent) -> Vec<Signal> {
        let returned = self.inner.on_event(ctx, e);
        if matches!(e, MarketEvent::Backfill(_)) || ctx.now().is_none_or(|t| t < self.from) {
            if let Ok(mut log) = self.log.lock() {
                log.fills.clear();
            }
            return returned;
        }
        // What the engine routes: queued signals first, then the returned
        // ones (the engine's own order); put back unchanged.
        let queued = driver::take_signals(ctx);
        let mut routed = queued.clone();
        routed.extend(returned.iter().cloned());
        for s in queued {
            ctx.submit(s);
        }
        let fills = self
            .log
            .lock()
            .map(|mut l| std::mem::take(&mut l.fills))
            .unwrap_or_default();
        let lines: Vec<Line> = match e {
            MarketEvent::Candle(c) => {
                let bars: Vec<_> = ctx.history(&c.instrument).collect();
                self.inner
                    .overlay(&c.instrument, &bars)
                    .into_iter()
                    .map(|(name, value)| Line {
                        instrument: c.instrument.clone(),
                        name: name.to_owned(),
                        value,
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        let positions: Vec<Position> = ctx.instruments().map(|i| ctx.position(&i.id)).collect();
        let open_orders: Vec<Order> = ctx
            .instruments()
            .flat_map(|i| ctx.open_orders(&i.id).cloned().collect::<Vec<_>>())
            .collect();
        let indicators: Vec<IndicatorValue> =
            ctx.latest_indicators().into_iter().cloned().collect();
        let levels = self.levels.clone();
        self.with_step(ctx, |s| {
            s.events.push(e.clone());
            s.fills.extend(fills);
            s.positions = positions;
            s.open_orders = open_orders;
            s.indicators = indicators;
            s.lines.extend(lines);
            s.levels = levels;
            s.signals.extend(routed);
        });
        returned
    }
    fn on_split(&mut self, ctx: &mut Context, split: &bot_core::Split) {
        self.inner.on_split(ctx, split);
    }
    fn on_candle(&mut self, ctx: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
        self.inner.on_candle(ctx, c)
    }
    fn on_fill(&mut self, ctx: &mut Context, f: &Fill) {
        if let Ok(mut log) = self.log.lock() {
            log.fills.push(f.clone());
        }
        self.inner.on_fill(ctx, f);
    }
    fn on_order(&mut self, ctx: &mut Context, order: &Order) {
        let d = decided(ctx, order);
        self.with_step(ctx, |s| s.orders.push(d));
        self.inner.on_order(ctx, order);
    }
    fn on_rejected(&mut self, ctx: &mut Context, signal: &Signal, reason: &str) {
        let r = Refusal {
            signal: signal.clone(),
            reason: reason.to_owned(),
        };
        self.with_step(ctx, |s| s.refused.push(r));
        self.inner.on_rejected(ctx, signal, reason);
    }
    fn fault(&self) -> Option<String> {
        self.inner.fault()
    }
    fn overlay(
        &self,
        instrument: &InstrumentId,
        bars: &[&bot_core::Candle],
    ) -> Vec<(&'static str, bot_core::Decimal)> {
        self.inner.overlay(instrument, bars)
    }
    fn overlay_panes(&self) -> Vec<strategy::OscillatorPane> {
        self.inner.overlay_panes()
    }
}

/// Runs `strategy` through the engine on `provider` and records every
/// event time from `from` on (module docs). Steps before `from` run (the
/// strategy's view must be built the same way) but aren't kept.
pub async fn explain<P: Provider + ?Sized>(
    provider: &P,
    strategy: Box<dyn Strategy>,
    params: Params,
    config: &EngineConfig,
    from: Timestamp,
) -> Result<Trace, EngineError> {
    let log = Arc::new(Mutex::new(Log::default()));
    let levels = strategy
        .overlay_panes()
        .into_iter()
        .flat_map(|p| p.levels.into_iter().map(move |l| (p.name.to_owned(), l)))
        .collect();
    let mut recorder = Recorder {
        inner: strategy,
        log: log.clone(),
        from,
        levels,
    };
    let run = engine::run(provider, &mut recorder, params, config).await?;
    let steps = log
        .lock()
        .map(|mut l| std::mem::take(&mut l.steps))
        .unwrap_or_default();
    let instruments = provider
        .resolve(&exchange::InstrumentQuery::Ids(config.whitelist.clone()))
        .await?;
    Ok(Trace {
        steps,
        run,
        instruments,
    })
}

/// An order as a run's journal holds it (`storage::JournalOrder`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedOrder {
    /// The id sent to the venue (run-tagged).
    pub client_id: String,
    pub instrument: InstrumentId,
    pub side: Side,
    /// The event time it was decided on (`Order::created_at`).
    pub created_at: Timestamp,
}

/// A fill as a run's books hold it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedFill {
    /// Its order's journal id; `None` for paper books (no journal).
    pub client_id: Option<String>,
    pub fill: Fill,
}

/// How one item compared (see [`Finding`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Replay and books agree exactly.
    Reproduced,
    /// Both have it, with different figures.
    Differs,
    /// The replay decided or filled it; the books don't hold it.
    OnlyInReplay,
    /// The books hold it; the replay didn't decide or fill it.
    OnlyInBooks,
}

/// One comparison of replay against books.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// The decision time (orders) or fill time.
    pub at: Timestamp,
    pub verdict: Verdict,
    /// What was compared: `order <id>` or `fill <id>`.
    pub subject: String,
    /// The figures on each side.
    pub detail: String,
}

/// Units, average price and fee total of one order's fills.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Filled {
    qty: Qty,
    /// Notional-weighted average price; `None` if it can't be computed.
    price: Option<Price>,
    fees: String,
}

fn filled(fills: &[&Fill], instrument: Option<&Instrument>) -> Filled {
    let qty: Qty = fills.iter().map(|f| f.qty).sum();
    let notional: Option<Notional> = instrument.map(|i| {
        fills
            .iter()
            .map(|f| i.notional(f.qty, f.price))
            .sum::<Notional>()
    });
    let price = match (notional, instrument) {
        (Some(n), Some(i)) if qty.is_positive() => i.price_for(n, qty).ok(),
        _ => None,
    };
    // Summed per asset (a venue order filled in several trades, or
    // journalled as several rows, pays one total in each).
    let mut fees: Vec<Fee> = Vec::new();
    for f in fills {
        let same = fees.iter_mut().find(|g| match (&**g, &f.fee) {
            (Fee::Base(_), Fee::Base(_)) | (Fee::Quote(_), Fee::Quote(_)) => true,
            (
                Fee::Other {
                    asset: a, value: x, ..
                },
                Fee::Other {
                    asset: b, value: y, ..
                },
            ) => a == b && x.is_some() == y.is_some(),
            _ => false,
        });
        match (same, &f.fee) {
            (Some(Fee::Base(q)), Fee::Base(r)) => *q += *r,
            (Some(Fee::Quote(n)), Fee::Quote(m)) => *n += *m,
            (
                Some(Fee::Other { amount, value, .. }),
                Fee::Other {
                    amount: a,
                    value: v,
                    ..
                },
            ) => {
                *amount += *a;
                *value = value.zip(*v).map(|(x, y)| x + y);
            }
            _ => fees.push(f.fee.clone()),
        }
    }
    Filled {
        qty,
        price,
        fees: fees.iter().map(fee_text).collect::<Vec<_>>().join(" + "),
    }
}

/// A fee as text: amount and in what.
pub fn fee_text(fee: &Fee) -> String {
    match fee {
        Fee::Base(q) => format!("{} base", q.get().normalize()),
        Fee::Quote(n) => format!("{} quote", n.get().normalize()),
        Fee::Other {
            asset,
            amount,
            value,
        } => match value {
            Some(v) => format!(
                "{} {asset} (= {} quote)",
                amount.get().normalize(),
                v.get().normalize()
            ),
            None => format!("{} {asset}", amount.get().normalize()),
        },
    }
}

fn filled_text(f: &Filled) -> String {
    let price = f
        .price
        .map_or_else(|| "?".to_owned(), |p| p.get().normalize().to_string());
    format!("{} @ {price}, fee {}", f.qty.get().normalize(), f.fees)
}

/// A books order as [`compare`] matches it: the journal rows of one venue
/// order (eToro's `.c<k>` closes / `.t<k>` take-profits of one decision)
/// under their shared base client id.
struct BooksOrder<'a> {
    client_id: &'a str,
    rows: Vec<&'a str>,
    instrument: InstrumentId,
    side: Side,
    created_at: Timestamp,
}

/// `id` without an eToro leg suffix (`.c<k>` close, `.t<k>` take-profit):
/// the client id the engine's order was sent under.
fn journal_base(id: &str) -> &str {
    match id.rsplit_once('.') {
        Some((base, leg))
            if leg.len() > 1
                && matches!(leg.as_bytes()[0], b'c' | b't')
                && leg[1..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            base
        }
        _ => id,
    }
}

/// Holds `trace` against a run's books (module docs). Only books items
/// the replay could have made are compared: orders decided and fills made
/// from the trace's first step to its last. An order of the books is the
/// replay's when instrument, side and decision time agree; its fills are
/// then compared in total (units, average price, fees). Fills without a
/// journal id (paper books) are matched by instrument, side and time.
/// Journal rows of one venue order (eToro: a sell closing several
/// positions, `<id>.c0`, `<id>.c1`; take-profits `<id>.t<k>`) count as one
/// order under the base id, their fills summed.
pub fn compare(trace: &Trace, orders: &[RecordedOrder], fills: &[RecordedFill]) -> Vec<Finding> {
    let (Some(first), Some(last)) = (trace.steps.first(), trace.steps.last()) else {
        return Vec::new();
    };
    let (from, to) = (first.at, last.at);
    let instrument = |id: &InstrumentId| trace.instruments.iter().find(|i| i.id == *id);
    let mut out = Vec::new();
    // One venue order per decision: eToro journals a market sell as
    // closes `<id>.c0`, `<id>.c1` … and take-profits as `<id>.t<k>`, rows
    // of the one order the engine sent (same side, same decision time).
    let mut books_orders: Vec<BooksOrder> = Vec::new();
    for o in orders
        .iter()
        .filter(|o| o.created_at >= from && o.created_at <= to)
    {
        let base = journal_base(&o.client_id);
        match books_orders.iter_mut().find(|b| {
            b.client_id == base
                && b.instrument == o.instrument
                && b.side == o.side
                && b.created_at == o.created_at
        }) {
            Some(b) => b.rows.push(o.client_id.as_str()),
            None => books_orders.push(BooksOrder {
                client_id: base,
                rows: vec![o.client_id.as_str()],
                instrument: o.instrument.clone(),
                side: o.side,
                created_at: o.created_at,
            }),
        }
    }
    let mut taken = vec![false; books_orders.len()];
    // Replay fills not settled through a journal match: compared by key.
    let mut loose: Vec<&Fill> = Vec::new();
    let replay_fills: Vec<&Fill> = trace.fills().collect();
    for d in trace.orders() {
        let o = &d.order;
        let mine: Vec<&Fill> = replay_fills
            .iter()
            .copied()
            .filter(|f| f.order_id == o.id)
            .collect();
        let hit = books_orders.iter().enumerate().position(|(k, b)| {
            !taken[k]
                && b.instrument == o.instrument
                && b.side == o.side
                && b.created_at == o.created_at
        });
        let Some(k) = hit else {
            loose.extend(mine);
            if !books_orders.is_empty() || fills.iter().all(|f| f.client_id.is_some()) {
                out.push(Finding {
                    at: o.created_at,
                    verdict: Verdict::OnlyInReplay,
                    subject: format!("order {}", o.id),
                    detail: format!(
                        "replay decided {} {} {}; the books journal no such order",
                        side_text(o.side),
                        o.instrument,
                        size_text(&o.size)
                    ),
                });
            }
            continue;
        };
        taken[k] = true;
        let b = &books_orders[k];
        out.push(Finding {
            at: o.created_at,
            verdict: Verdict::Reproduced,
            subject: format!("order {} = {}", o.id, b.client_id),
            detail: format!(
                "{} {} decided at the same event",
                side_text(o.side),
                o.instrument
            ),
        });
        let theirs: Vec<&Fill> = fills
            .iter()
            .filter(|f| {
                f.client_id.as_deref().is_some_and(|c| b.rows.contains(&c)) && f.fill.ts <= to
            })
            .map(|f| &f.fill)
            .collect();
        let subject = format!("fill of {}", b.client_id);
        let i = instrument(&o.instrument);
        match (mine.is_empty(), theirs.is_empty()) {
            (true, true) => {}
            (false, true) => out.push(Finding {
                at: mine[0].ts,
                verdict: Verdict::OnlyInReplay,
                subject,
                detail: format!(
                    "replay filled {}; the books hold no fill of it",
                    filled_text(&filled(&mine, i))
                ),
            }),
            (true, false) => out.push(Finding {
                at: theirs[0].ts,
                verdict: Verdict::OnlyInBooks,
                subject,
                detail: format!(
                    "books filled {}; the replay's model didn't fill it by the window's end",
                    filled_text(&filled(&theirs, i)),
                ),
            }),
            (false, false) => {
                let (r, v) = (filled(&mine, i), filled(&theirs, i));
                let same = r == v;
                out.push(Finding {
                    at: theirs[0].ts,
                    verdict: if same {
                        Verdict::Reproduced
                    } else {
                        Verdict::Differs
                    },
                    subject,
                    detail: if same {
                        format!("{}{}", filled_text(&r), gap(theirs[0].ts, mine[0].ts))
                    } else {
                        format!(
                            "books {}; replay {} (the fill model, not the venue){}",
                            filled_text(&v),
                            filled_text(&r),
                            gap(theirs[0].ts, mine[0].ts)
                        )
                    },
                });
            }
        }
    }
    for (k, b) in books_orders.iter().enumerate() {
        if !taken[k] {
            out.push(Finding {
                at: b.created_at,
                verdict: Verdict::OnlyInBooks,
                subject: format!("order {}", b.client_id),
                detail: format!(
                    "books journal {} {} decided then; the replay decided no such order",
                    side_text(b.side),
                    b.instrument
                ),
            });
        }
    }
    // Fills not tied to a journal row (paper books, and the replay's fills
    // of orders no journal row matched): by instrument, side and time.
    let mut theirs: Vec<&Fill> = fills
        .iter()
        .filter(|f| f.client_id.is_none() && f.fill.ts >= from && f.fill.ts <= to)
        .map(|f| &f.fill)
        .collect();
    for f in loose {
        let hit = theirs
            .iter()
            .position(|b| b.instrument == f.instrument && b.side == f.side && b.ts == f.ts);
        let subject = format!("fill of {}", f.order_id);
        let i = instrument(&f.instrument);
        match hit {
            Some(k) => {
                let b = theirs.remove(k);
                let (r, v) = (filled(&[f], i), filled(&[b], i));
                out.push(Finding {
                    at: f.ts,
                    verdict: if r == v {
                        Verdict::Reproduced
                    } else {
                        Verdict::Differs
                    },
                    subject,
                    detail: if r == v {
                        filled_text(&r)
                    } else {
                        format!("books {}; replay {}", filled_text(&v), filled_text(&r))
                    },
                });
            }
            None => out.push(Finding {
                at: f.ts,
                verdict: Verdict::OnlyInReplay,
                subject,
                detail: format!(
                    "replay filled {} {}; the books hold no fill then",
                    side_text(f.side),
                    filled_text(&filled(&[f], i))
                ),
            }),
        }
    }
    for b in theirs {
        out.push(Finding {
            at: b.ts,
            verdict: Verdict::OnlyInBooks,
            subject: format!("fill {}", b.order_id),
            detail: format!(
                "books filled {} {} {}; the replay made no such fill",
                side_text(b.side),
                b.instrument,
                filled_text(&filled(&[b], instrument(&b.instrument)))
            ),
        });
    }
    out.sort_by_key(|f| f.at);
    out
}

fn side_text(s: Side) -> &'static str {
    match s {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

/// How much later (or earlier) the books' fill came than the model's,
/// when the times differ: a venue fills when the order reaches it, the
/// model at a bar's open.
fn gap(books: Timestamp, replay: Timestamp) -> String {
    let ms = books.as_millis() - replay.as_millis();
    match ms.cmp(&0) {
        std::cmp::Ordering::Equal => String::new(),
        std::cmp::Ordering::Greater => format!("; the books' fill came {ms} ms after the model's"),
        std::cmp::Ordering::Less => format!("; the books' fill came {} ms before the model's", -ms),
    }
}

/// An order size as text: units, or a quote budget.
pub fn size_text(s: &Size) -> String {
    match s {
        Size::Base(q) => format!("{} units", q.get().normalize()),
        Size::Quote(n) => format!("budget {} quote", n.get().normalize()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BacktestProvider, DataDir, PaperConfig};
    use bot_core::{FillSpec, Interval, Liquidity, OrderId};
    use exchange::paper::{BpsSlippage, FeeAsset, RateFee};
    use rust_decimal_macros::dec;

    const HOUR: i64 = 3_600_000;

    fn btc() -> InstrumentId {
        "binance:BTCUSDT".parse().unwrap()
    }

    /// The sma_trend fixture (`tests/fixtures/sma_trend`): flat 1h BTC
    /// candles at 100, 100, 100, 110, 112, 105, 104; period 3, no band, fee
    /// 0.1% received, slippage 10 bps, budget 1009.08.
    async fn trace(from_hour: i64) -> Trace {
        let dir = DataDir::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sma_trend"
        ));
        let provider = BacktestProvider::from_cache(
            &dir,
            &[btc()],
            Interval::H1,
            Timestamp::from_millis(0),
            Timestamp::from_millis(7 * HOUR),
            PaperConfig {
                fees: RateFee::new(dec!(0.001), dec!(0.001), FeeAsset::Received).unwrap(),
                slippage: BpsSlippage::new(dec!(10)).unwrap(),
                initial_cash: Notional::new(dec!(1009.08)),
            },
        )
        .unwrap();
        let params = Params::from_toml(
            r#"coin = "binance:BTCUSDT"
               sma_period = 3
               quote_amount = "1009.08"
               fee = "0.001"
               slippage_bps = "10""#,
        )
        .unwrap();
        let s = strategy::build("sma_trend", &params).unwrap();
        let config = EngineConfig {
            whitelist: vec![btc()],
            history_len: 10,
            ..Default::default()
        };
        explain(
            &provider,
            s,
            params,
            &config,
            Timestamp::from_millis(from_hour * HOUR),
        )
        .await
        .unwrap()
    }

    fn close_of(hour: i64) -> Timestamp {
        Timestamp::from_millis(hour * HOUR + HOUR - 1)
    }

    /// The buy bar t3 (by hand, as `tests/sma_trend.rs`): SMA(100, 100,
    /// 110) = 103.33… (band 0: no upper/lower line), close 110 above →
    /// buy, budget 1009.08. Reference = the close on tick (no slippage:
    /// risk sizes at the price the decision saw) 110; 1009.08 / 110 =
    /// 9.1734545… → lot 0.00001: 9.17345. The
    /// fill at t4's open: 112 × 1.001 = 112.112 → 112.12, 1009.08 / 112.12
    /// = 9 BTC, fee 0.009 BTC.
    #[tokio::test]
    async fn the_buy_bar_shows_the_lines_the_sizing_and_the_fill() {
        let t = trace(0).await;
        let step = t.step_at(close_of(3)).unwrap();
        assert_eq!(step.at, close_of(3));
        assert!(step.positions[0].is_flat());
        // Band 0: the SMA is the only line.
        assert_eq!(step.lines.len(), 1);
        assert_eq!(step.lines[0].name, "sma");
        assert_eq!(step.lines[0].value.round_dp(6), dec!(103.333333));
        assert_eq!(step.signals.len(), 1);
        assert_eq!(step.orders.len(), 1);
        let d = &step.orders[0];
        assert_eq!(d.order.id, OrderId::new("o-1").unwrap());
        assert_eq!(d.order.size, Size::Quote(Notional::new(dec!(1009.08))));
        assert_eq!(d.order.created_at, close_of(3));
        assert_eq!(d.last_close, Some(Price::new(dec!(110))));
        assert_eq!(d.reference, Some(Price::new(dec!(110))));
        assert_eq!(d.units_at_reference, Some(Qty::new(dec!(9.17345))));
        assert!(step.fills.is_empty());

        let next = t.step_at(close_of(4)).unwrap();
        assert_eq!(next.fills.len(), 1);
        let f = &next.fills[0];
        assert_eq!(f.ts, Timestamp::from_millis(4 * HOUR));
        assert_eq!(f.price, Price::new(dec!(112.12)));
        assert_eq!(f.qty, Qty::new(dec!(9)));
        assert_eq!(f.fee, Fee::Base(Qty::new(dec!(0.009))));
        assert_eq!(next.positions[0].qty(), Qty::new(dec!(8.991)));
        assert!(next.signals.is_empty(), "long and above: hold");
    }

    #[test]
    fn a_fill_time_gap_is_said() {
        let t = |ms| Timestamp::from_millis(ms);
        assert_eq!(gap(t(5), t(5)), "");
        assert_eq!(
            gap(t(14_401_300), t(14_400_000)),
            "; the books' fill came 1300 ms after the model's"
        );
        assert_eq!(
            gap(t(0), t(7)),
            "; the books' fill came 7 ms before the model's"
        );
    }

    /// Steps before `from` run but aren't kept.
    #[tokio::test]
    async fn steps_start_at_from() {
        let t = trace(4).await;
        assert_eq!(t.steps.first().unwrap().at, close_of(4));
        assert_eq!(t.steps.len(), 3);
        assert_eq!(t.run.fills.len(), 2, "the whole run still ran");
    }

    fn fill(order: &str, side: Side, hour: i64, qty: &str, price: &str, fee: Fee) -> Fill {
        Fill::new(FillSpec {
            order_id: OrderId::new(order).unwrap(),
            instrument: btc(),
            side,
            qty: Qty::new(qty.parse().unwrap()),
            price: Price::new(price.parse().unwrap()),
            fee,
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(hour * HOUR),
        })
        .unwrap()
    }

    fn journal(id: &str, side: Side, hour: i64) -> RecordedOrder {
        RecordedOrder {
            client_id: id.into(),
            instrument: btc(),
            side,
            created_at: close_of(hour),
        }
    }

    fn books_buy(price: &str) -> RecordedFill {
        RecordedFill {
            client_id: Some("tb1-o-1".into()),
            fill: fill(
                "tb1-o-1",
                Side::Buy,
                4,
                "9",
                price,
                Fee::Base(Qty::new(dec!(0.009))),
            ),
        }
    }

    /// Books that journal the buy at t3 and the sell at t5, with the
    /// model's very fills: every item reproduced.
    #[tokio::test]
    async fn matching_books_are_reproduced() {
        let t = trace(0).await;
        let sell = RecordedFill {
            client_id: Some("tb1-o-2".into()),
            fill: fill(
                "tb1-o-2",
                Side::Sell,
                6,
                "8.991",
                "103.89",
                Fee::Quote(Notional::new(dec!(0.93407499))),
            ),
        };
        let found = compare(
            &t,
            &[
                journal("tb1-o-1", Side::Buy, 3),
                journal("tb1-o-2", Side::Sell, 5),
            ],
            &[books_buy("112.12"), sell],
        );
        assert_eq!(found.len(), 4, "{found:#?}");
        assert!(
            found.iter().all(|f| f.verdict == Verdict::Reproduced),
            "{found:#?}"
        );
    }

    /// eToro closes the sell as two positions: rows `tb1-o-2.c0` (5 @
    /// 103.89, fee 0.1% = 0.51945) and `.c1` (3.991 @ 103.89, fee
    /// 0.41462499), decided at t5. Together 8.991 @ 103.89, fee
    /// 0.93407499: the model's one fill. Before the fix: one row matched
    /// (fill differs: 5 vs 8.991), the other only in the books.
    #[tokio::test]
    async fn an_etoro_sell_split_over_positions_is_one_order() {
        let t = trace(0).await;
        let leg = |id: &str, qty: &str, fee| RecordedFill {
            client_id: Some(id.into()),
            fill: fill(
                id,
                Side::Sell,
                6,
                qty,
                "103.89",
                Fee::Quote(Notional::new(fee)),
            ),
        };
        let found = compare(
            &t,
            &[
                journal("tb1-o-1", Side::Buy, 3),
                journal("tb1-o-2.c0", Side::Sell, 5),
                journal("tb1-o-2.c1", Side::Sell, 5),
            ],
            &[
                books_buy("112.12"),
                leg("tb1-o-2.c0", "5", dec!(0.51945)),
                leg("tb1-o-2.c1", "3.991", dec!(0.41462499)),
            ],
        );
        let verdicts: Vec<(Verdict, &str)> = found
            .iter()
            .map(|f| (f.verdict, f.subject.as_str()))
            .collect();
        assert_eq!(
            verdicts,
            vec![
                (Verdict::Reproduced, "order o-1 = tb1-o-1"),
                (Verdict::Reproduced, "fill of tb1-o-1"),
                (Verdict::Reproduced, "order o-2 = tb1-o-2"),
                (Verdict::Reproduced, "fill of tb1-o-2"),
            ],
            "{found:#?}"
        );
        assert_eq!(journal_base("tb1-o-2.t3"), "tb1-o-2");
        assert_eq!(journal_base("tb1-o-2"), "tb1-o-2");
        assert_eq!(journal_base("x.cat"), "x.cat");
    }

    /// The venue filled the buy at 112.30, not the model's 112.12; and the
    /// books hold no sell: the decision is reproduced, the fill differs,
    /// the replay's sell (decided t5, filled t6) is only in the replay.
    #[tokio::test]
    async fn an_altered_fill_and_a_missing_order_are_reported() {
        let t = trace(0).await;
        let found = compare(
            &t,
            &[journal("tb1-o-1", Side::Buy, 3)],
            &[books_buy("112.3")],
        );
        let verdicts: Vec<(Verdict, &str)> = found
            .iter()
            .map(|f| (f.verdict, f.subject.as_str()))
            .collect();
        assert_eq!(
            verdicts,
            vec![
                (Verdict::Reproduced, "order o-1 = tb1-o-1"),
                (Verdict::Differs, "fill of tb1-o-1"),
                (Verdict::OnlyInReplay, "order o-2"),
                (Verdict::OnlyInReplay, "fill of o-2"),
            ]
        );
        assert!(
            found[1].detail.contains("books 9 @ 112.3"),
            "{}",
            found[1].detail
        );
        assert!(
            found[1].detail.contains("replay 9 @ 112.12"),
            "{}",
            found[1].detail
        );
    }

    /// A journal row the replay never decided (a buy at t1, where close
    /// 100 is not above SMA) is reported, not hidden.
    #[tokio::test]
    async fn an_order_only_in_the_books_is_reported() {
        let t = trace(0).await;
        let found = compare(&t, &[journal("tb1-o-9", Side::Buy, 2)], &[]);
        assert!(found.iter().any(|f| f.verdict == Verdict::OnlyInBooks
            && f.subject == "order tb1-o-9"
            && f.at == close_of(2)));
    }

    /// Paper books (no journal): fills matched by instrument, side, time.
    #[tokio::test]
    async fn paper_fills_are_matched_by_time() {
        let t = trace(0).await;
        let paper = |f: Fill| RecordedFill {
            client_id: None,
            fill: f,
        };
        let found = compare(
            &t,
            &[],
            &[
                paper(fill(
                    "o-1",
                    Side::Buy,
                    4,
                    "9",
                    "112.12",
                    Fee::Base(Qty::new(dec!(0.009))),
                )),
                paper(fill(
                    "o-2",
                    Side::Sell,
                    6,
                    "8.991",
                    "103.88",
                    Fee::Quote(Notional::new(dec!(0.93407499))),
                )),
            ],
        );
        let verdicts: Vec<Verdict> = found.iter().map(|f| f.verdict).collect();
        assert_eq!(
            verdicts,
            vec![Verdict::Reproduced, Verdict::Differs],
            "{found:#?}"
        );
    }
}
