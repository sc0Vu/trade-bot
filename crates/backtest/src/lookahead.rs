//! The no-lookahead property (invariant 2) as a check any strategy can be
//! put through, not only the built-ins the tests name.
//!
//! For each cut point t (up to `cuts` close times spread over the series)
//! every candle opening after t's close is rewritten: halved on the even
//! instruments (in the order given), doubled on the odd ones. A run on the
//! rewritten feed must make exactly the decisions the original run made up
//! to t's close (every order accepted and every signal refused, with its
//! time) and the same fills up to then: they come from candles up to t, so
//! nothing later may change them. Decisions are compared, not only fills:
//! a strategy peeking one bar ahead changes an order decided at t, which
//! fills after t, where a fills-only comparison wouldn't look. A strategy,
//! engine or broker that reads ahead breaks it.
//!
//! Market-wide series (`MarketEvent::Indicator`) go through the same test
//! ([`check_lookahead_with_events`]): every value that became known after
//! t is doubled (0 → 1), so a strategy that reads a value before its
//! `known_at` changes a decision up to t. A test-built strategy that
//! captures the series itself could still cheat unseen: the builder is
//! handed the candle feed only.
//!
//! Filings (`MarketEvent::Filing`) known after t gain item 1.03
//! (bankruptcy) or lose it, and depeg events after t flip, so the engine's
//! filing and depeg gates are held to the same rule: a refusal up to t
//! that depends on one of them is a peek.
//!
//! A pass is meaningful only if the rewrite changed something later
//! (`future_mattered`): a strategy that never trades passes vacuously.
//! Runs use the default fill model on a spot paper broker; the cost is one
//! full backtest per cut.

use crate::{BacktestProvider, PaperConfig};
use bot_core::{
    Candle, CandleSpec, Decimal, Fill, Instrument, MarketEvent, Order, Signal, Timestamp,
};
use engine::{EngineConfig, EngineError, RunReport};
use std::sync::{Arc, Mutex};
use strategy::{Context, Params, Strategy, StrategyError};
use thiserror::Error;

/// Builds a fresh strategy for one run, given that run's feed (module
/// docs: only a test uses the feed).
pub type BuildStrategy<'a> =
    dyn Fn(&[Candle]) -> Result<Box<dyn Strategy>, StrategyError> + Send + Sync + 'a;

/// A decision the strategy made, as the check compares them: when, and
/// what (the accepted order or the refused signal, as text).
type Decision = (Timestamp, String);

/// Wraps the strategy under test, logging its decisions; forwards every
/// hook unchanged.
struct Recorder {
    inner: Box<dyn Strategy>,
    log: Arc<Mutex<Vec<Decision>>>,
}

impl Recorder {
    fn note(&self, ctx: &Context, what: String) {
        let at = ctx.now().unwrap_or(Timestamp::from_millis(0));
        if let Ok(mut l) = self.log.lock() {
            l.push((at, what));
        }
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
        self.inner.on_event(ctx, e)
    }
    fn on_candle(&mut self, ctx: &mut Context, c: &Candle) -> Vec<Signal> {
        self.inner.on_candle(ctx, c)
    }
    fn on_fill(&mut self, ctx: &mut Context, f: &Fill) {
        self.inner.on_fill(ctx, f);
    }
    fn on_order(&mut self, ctx: &mut Context, order: &Order) {
        self.note(ctx, format!("order {order:?}"));
        self.inner.on_order(ctx, order);
    }
    fn on_rejected(&mut self, ctx: &mut Context, signal: &Signal, reason: &str) {
        self.note(ctx, format!("refused {signal:?}: {reason}"));
        self.inner.on_rejected(ctx, signal, reason);
    }
    fn fault(&self) -> Option<String> {
        self.inner.fault()
    }
}

/// What the check found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookaheadReport {
    /// Cut points checked.
    pub cuts: usize,
    /// Whether rewriting the future changed any later fill at all (else
    /// the pass says nothing: the strategy may not have traded).
    pub future_mattered: bool,
}

/// Why the check failed.
#[derive(Debug, Error)]
pub enum LookaheadError {
    /// Fills or rejections up to `cut` changed when only later candles did.
    #[error("{what} up to {cut} changed when only candles after it did: the strategy reads ahead")]
    Changed { cut: Timestamp, what: &'static str },
    #[error("no candles to check")]
    NoData,
    #[error(transparent)]
    Strategy(#[from] StrategyError),
    #[error(transparent)]
    Engine(#[from] EngineError),
}

/// Runs the check (module docs) with a fresh strategy from `build` per
/// run. `build` is handed that run's feed only so a test can build a
/// strategy that cheats; a real builder ignores it.
pub async fn check_lookahead(
    instruments: &[Instrument],
    candles: &[Candle],
    paper: PaperConfig,
    build: &BuildStrategy<'_>,
    params: &Params,
    config: &EngineConfig,
    cuts: usize,
) -> Result<LookaheadReport, LookaheadError> {
    check_lookahead_with_events(
        instruments,
        candles,
        &[],
        paper,
        build,
        params,
        config,
        cuts,
    )
    .await
}

/// [`check_lookahead`] with extra events merged into every run
/// (`BacktestProvider::with_events`); indicator values known after each
/// cut are rewritten with the candles (module docs).
#[allow(clippy::too_many_arguments)]
pub async fn check_lookahead_with_events(
    instruments: &[Instrument],
    candles: &[Candle],
    events: &[MarketEvent],
    paper: PaperConfig,
    build: &BuildStrategy<'_>,
    params: &Params,
    config: &EngineConfig,
    cuts: usize,
) -> Result<LookaheadReport, LookaheadError> {
    let mut closes: Vec<Timestamp> = candles.iter().map(|c| c.close_time).collect();
    closes.sort();
    closes.dedup();
    if closes.is_empty() || cuts == 0 {
        return Err(LookaheadError::NoData);
    }
    let run = |feed: Vec<Candle>, extra: Vec<MarketEvent>| async move {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut s = Recorder {
            inner: build(&feed)?,
            log: log.clone(),
        };
        let provider = BacktestProvider::new(instruments.to_vec(), feed, paper).with_events(extra);
        let report = engine::run(&provider, &mut s, params.clone(), config).await?;
        let decisions = log.lock().map(|l| l.clone()).unwrap_or_default();
        Ok::<(RunReport, Vec<Decision>), LookaheadError>((report, decisions))
    };
    let (base, base_decisions) = run(candles.to_vec(), events.to_vec()).await?;
    // Evenly spread, the last close excluded (nothing after it to rewrite).
    let usable = closes.len().saturating_sub(1).max(1);
    let n = cuts.min(usable);
    let points: Vec<Timestamp> = (0..n).map(|k| closes[k * usable / n]).collect();
    let mut future_mattered = false;
    for cut in &points {
        let (alt, alt_decisions) = run(
            rewrite_after(instruments, candles, *cut),
            rewrite_events_after(events, *cut),
        )
        .await?;
        let early = |d: &[Decision]| -> Vec<Decision> {
            d.iter().filter(|(t, _)| t <= cut).cloned().collect()
        };
        if early(&base_decisions) != early(&alt_decisions) {
            return Err(LookaheadError::Changed {
                cut: *cut,
                what: "decisions",
            });
        }
        let early_fills = |r: &RunReport| -> Vec<_> {
            r.fills.iter().filter(|f| f.ts <= *cut).cloned().collect()
        };
        if early_fills(&base) != early_fills(&alt) {
            return Err(LookaheadError::Changed {
                cut: *cut,
                what: "fills",
            });
        }
        let early_rejections = |r: &RunReport| -> Vec<_> {
            r.rejections
                .iter()
                .filter(|x| x.at.is_none_or(|t| t <= *cut))
                .cloned()
                .collect()
        };
        if early_rejections(&base) != early_rejections(&alt) {
            return Err(LookaheadError::Changed {
                cut: *cut,
                what: "rejections",
            });
        }
        future_mattered |= base.fills != alt.fills;
    }
    Ok(LookaheadReport {
        cuts: points.len(),
        future_mattered,
    })
}

/// `candles` with every bar opening after `cut` scaled: × 0.5 on the even
/// instruments of `instruments`, × 2 on the odd ones.
fn rewrite_after(instruments: &[Instrument], candles: &[Candle], cut: Timestamp) -> Vec<Candle> {
    candles
        .iter()
        .map(|c| {
            if c.open_time <= cut {
                return c.clone();
            }
            let odd = instruments
                .iter()
                .position(|i| i.id == c.instrument)
                .is_some_and(|k| k % 2 == 1);
            let f = if odd {
                Decimal::TWO
            } else {
                Decimal::new(5, 1)
            };
            let s: CandleSpec = c.clone().into();
            Candle::new(CandleSpec {
                open: s.open * f,
                high: s.high * f,
                low: s.low * f,
                close: s.close * f,
                quote_volume: s.quote_volume * f,
                ..s
            })
            .unwrap_or_else(|_| c.clone())
        })
        .collect()
}

/// `events` with every indicator value known after `cut` doubled (0 → 1),
/// every filing known after it with item 1.03 toggled, every depeg after
/// it flipped; other events unchanged.
fn rewrite_events_after(events: &[MarketEvent], cut: Timestamp) -> Vec<MarketEvent> {
    events
        .iter()
        .map(|e| match e {
            MarketEvent::Indicator(v) if v.known_at > cut => {
                let mut spec: bot_core::IndicatorSpec = v.clone().into();
                spec.value = if spec.value.is_zero() {
                    Decimal::ONE
                } else {
                    spec.value * Decimal::TWO
                };
                bot_core::IndicatorValue::new(spec)
                    .map(MarketEvent::Indicator)
                    .unwrap_or_else(|_| e.clone())
            }
            MarketEvent::Filing(f) if f.known_at > cut => {
                let mut spec: bot_core::FilingSpec = f.clone().into();
                if f.has_item(bot_core::ITEM_BANKRUPTCY) {
                    spec.items.retain(|i| i != bot_core::ITEM_BANKRUPTCY);
                } else {
                    spec.items.push(bot_core::ITEM_BANKRUPTCY.to_owned());
                }
                bot_core::Filing::new(spec)
                    .map(MarketEvent::Filing)
                    .unwrap_or_else(|_| e.clone())
            }
            MarketEvent::Depeg {
                asset,
                depegged,
                price,
                ts,
            } if *ts > cut => MarketEvent::Depeg {
                asset: asset.clone(),
                depegged: !depegged,
                price: *price,
                ts: *ts,
            },
            _ => e.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{btcusdt, candle};
    use bot_core::{Notional, OrderKind, Qty, Side, Size};
    use exchange::paper::{BpsSlippage, RateFee};
    use rust_decimal_macros::dec;

    fn paper() -> PaperConfig {
        PaperConfig {
            fees: RateFee::zero(),
            slippage: BpsSlippage::zero(),
            initial_cash: Notional::new(dec!(100000)),
        }
    }

    fn buy(c: &Candle) -> Signal {
        Signal::Submit {
            instrument: c.instrument.clone(),
            side: Side::Buy,
            size: Size::Base(Qty::new(dec!(1))),
            kind: OrderKind::Market,
        }
    }

    /// Buys 1 whenever the close beats the previous close: honest.
    struct Honest;
    impl Strategy for Honest {
        fn name(&self) -> &str {
            "honest"
        }
        fn on_candle(&mut self, ctx: &mut Context, c: &Candle) -> Vec<Signal> {
            let prev = ctx.history(&c.instrument).rev().nth(1).map(|p| p.close);
            if prev.is_some_and(|p| c.close > p) {
                vec![buy(c)]
            } else {
                vec![]
            }
        }
    }

    /// Cheats by one bar: buys when the *next* bar (read from a copy of the
    /// run's feed) closes higher.
    struct Peeker(Vec<Candle>);
    impl Strategy for Peeker {
        fn name(&self) -> &str {
            "peeker"
        }
        fn on_candle(&mut self, _: &mut Context, c: &Candle) -> Vec<Signal> {
            let next = self.0.iter().find(|n| n.open_time > c.open_time);
            if next.is_some_and(|n| n.close > c.close) {
                vec![buy(c)]
            } else {
                vec![]
            }
        }
    }

    /// Never trades.
    struct Idle;
    impl Strategy for Idle {
        fn name(&self) -> &str {
            "idle"
        }
    }

    fn bars() -> Vec<Candle> {
        let id = btcusdt().id.clone();
        ["100", "101", "103", "102", "104", "106", "105", "107"]
            .iter()
            .enumerate()
            .map(|(i, p)| candle(&id, i as i64, [p, p, p, p]))
            .collect()
    }

    fn config() -> EngineConfig {
        EngineConfig {
            whitelist: vec![btcusdt().id.clone()],
            history_len: 10,
            ..Default::default()
        }
    }

    async fn check(build: &BuildStrategy<'_>) -> Result<LookaheadReport, LookaheadError> {
        check_lookahead(
            &[btcusdt()],
            &bars(),
            paper(),
            build,
            &Params::default(),
            &config(),
            7,
        )
        .await
    }

    #[tokio::test]
    async fn an_honest_strategy_passes_and_the_future_mattered() {
        let r = check(&|_| Ok(Box::new(Honest))).await.unwrap();
        assert_eq!(r.cuts, 7);
        assert!(r.future_mattered);
    }

    /// 100 → 101 at bar 1: the peeker buys at bar 0 in the original. Cut
    /// at bar 0's close: bar 1 is halved (50.5 < 100), so on the rewritten
    /// feed it doesn't buy at bar 0, a decision at the cut that changed.
    /// Its fill (bar 1's open) is after the cut: a fills-only check misses
    /// it.
    #[tokio::test]
    async fn a_one_bar_peek_is_caught_by_its_decisions() {
        let err = check(&|feed| Ok(Box::new(Peeker(feed.to_vec()))))
            .await
            .unwrap_err();
        assert!(
            matches!(err, LookaheadError::Changed { what: "decisions", cut } if cut.as_millis() == 3_599_999),
            "{err}"
        );
    }

    /// Buys 1 on each bar while the known VIX is above 20.
    struct Gate;
    impl Strategy for Gate {
        fn name(&self) -> &str {
            "gate"
        }
        fn on_candle(&mut self, ctx: &mut Context, c: &Candle) -> Vec<Signal> {
            let vix = "vix".parse().unwrap();
            if ctx.indicator(&vix).is_some_and(|v| v.value > dec!(20)) {
                vec![buy(c)]
            } else {
                vec![]
            }
        }
    }

    /// VIX 15 known at 2.5 h, 25 at 4.5 h. Reading only what is known
    /// passes; and the rewrite reaches the series: a cut before 2.5 h
    /// doubles 15 to 30, so the gate opens two bars early (future mattered).
    #[tokio::test]
    async fn indicator_values_are_rewritten_after_the_cut() {
        const H: i64 = 3_600_000;
        let value = |day: i64, v, at: i64| {
            MarketEvent::Indicator(
                bot_core::IndicatorValue::new(bot_core::IndicatorSpec {
                    series: "vix".parse().unwrap(),
                    day: Timestamp::from_millis(day * 86_400_000),
                    value: v,
                    known_at: Timestamp::from_millis(at),
                })
                .unwrap(),
            )
        };
        let events = vec![
            value(-2, dec!(15), 2 * H + H / 2),
            value(-1, dec!(25), 4 * H + H / 2),
        ];
        let r = check_lookahead_with_events(
            &[btcusdt()],
            &bars(),
            &events,
            paper(),
            &|_| Ok(Box::new(Gate)),
            &Params::default(),
            &config(),
            7,
        )
        .await
        .unwrap();
        assert!(r.future_mattered);
        let doubled = rewrite_events_after(&events, Timestamp::from_millis(2 * H));
        assert_eq!(doubled[0], value(-2, dec!(30), 2 * H + H / 2));
        assert_eq!(doubled[1], value(-1, dec!(50), 4 * H + H / 2));
        assert_eq!(
            rewrite_events_after(&events, Timestamp::from_millis(5 * H)),
            events
        );
    }

    /// The engine's gates under the check: an 8-K (item 2.02) known at
    /// 4.5 h and USDT depegged at 2.5 h, back at 3.5 h. The honest buyer
    /// passes; the rewrite reaches both (a cut before 4.5 h makes the
    /// filing a bankruptcy, refusing the buys after it), so the pass means
    /// something.
    #[tokio::test]
    async fn filings_and_depegs_are_rewritten_after_the_cut() {
        const H: i64 = 3_600_000;
        let filing = |items: &[&str]| {
            MarketEvent::Filing(
                bot_core::Filing::new(bot_core::FilingSpec {
                    instrument: btcusdt().id.clone(),
                    form: "8-K".into(),
                    items: items.iter().map(|s| (*s).to_owned()).collect(),
                    accession: "0000320193-25-000077".into(),
                    accepted_at: Timestamp::from_millis(4 * H),
                    known_at: Timestamp::from_millis(4 * H + H / 2),
                })
                .unwrap(),
            )
        };
        let depeg = |depegged: bool, at: i64| MarketEvent::Depeg {
            asset: bot_core::Asset::new("USDT").unwrap(),
            depegged,
            price: bot_core::Price::new(dec!(0.97)),
            ts: Timestamp::from_millis(at),
        };
        let events = vec![
            depeg(true, 2 * H + H / 2),
            depeg(false, 3 * H + H / 2),
            filing(&["2.02"]),
        ];
        let r = check_lookahead_with_events(
            &[btcusdt()],
            &bars(),
            &events,
            paper(),
            &|_| Ok(Box::new(Honest)),
            &Params::default(),
            &config(),
            7,
        )
        .await
        .unwrap();
        assert!(r.future_mattered);
        let cut = rewrite_events_after(&events, Timestamp::from_millis(3 * H));
        assert_eq!(
            cut,
            vec![
                events[0].clone(),
                depeg(true, 3 * H + H / 2),
                filing(&["2.02", "1.03"])
            ]
        );
        assert_eq!(
            rewrite_events_after(&cut, Timestamp::from_millis(3 * H))[2],
            filing(&["2.02"])
        );
    }

    #[tokio::test]
    async fn a_strategy_that_never_trades_passes_vacuously() {
        let r = check(&|_| Ok(Box::new(Idle))).await.unwrap();
        assert!(!r.future_mattered);
    }
}
