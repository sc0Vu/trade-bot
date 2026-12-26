//! `funding_spread`: cross-sectional funding carry on perpetuals,
//! market-neutral. Short the coins whose longs have paid the most funding
//! lately, long the ones that paid the least (or were paid).
//!
//! Each `MarketEvent::Funding` of a listed coin is kept for `window_hours`.
//! On a bar closing at a multiple of `rebalance_bars` bars since the epoch,
//! with every coin's candle in and nothing of ours working: rank the coins
//! by the sum of their funding rates settled in the last `window_hours`
//! (a sum over the same span, so a coin settling every 4 h compares fairly
//! with one settling every 8 h); short the highest `k`, long the lowest
//! `k`, each at `capital` / (2k) of notional at the deciding close
//! (lot-rounded); every other coin flat. Ties rank in listed order (a tie
//! at the top shorts the later one). A coin with no settlement in the
//! window (not seen yet: funding isn't replayed before a backtest's start
//! or a live run's), delisting or halted is not ranked; a delisting one is
//! closed (reduce-only), a halted one waits. Fewer than 2k rankable coins
//! → as many pairs as fit. Before a full window has passed the ranking
//! reads the shorter span seen so far. On spot the short side is flat.
//!
//! Orders: `builtin::signed` (shared with `long_short_momentum`): a flip
//! closes reduce-only first and opens the other side at the next decision,
//! exits and cuts are reduce-only, a same-side resize only beyond `band`.
//! Reductions are emitted first. Sizes come from `capital`, not the wallet
//! (invariant 5). State: the funding window per coin.
//!
//! Why it might hold: funding is a cash flow, not a forecast. A perpetual's
//! longs pay its shorts while the perp trades above spot, and they do so
//! most where leveraged demand to be long is most crowded; the short leg
//! collects that, the long leg pays little or is paid. Shorting the crowded
//! side may also earn on price, if crowded longs unwind. Why it might not:
//! the coin whose longs pay the most is often the one rising fastest (a
//! squeeze takes the short leg's price loss past a week's funding), the
//! spread between big coins is small (most sit at the 0.01% default rate),
//! and each rotation is four taker fills with slippage: deciding often
//! hands the carry to fees.
//!
//! Measured 2026-12-26 (results `funding-spread-perps`; 4h, 2x cross,
//! capital = wallet 1000): every run collected funding, but price decides
//! the sign. 24 Binance perps, walk-forward 2023–Sep 2026 (window_hours
//! {72, 168, 504} × k {2, 3, 5} × rebalance_bars {6, 42}): picks +146%,
//! median +80%, holding the 24 +57%. 22 Hyperliquid perps, Sep 2025–Dec
//! 2026: picks −36%; Sep 2024–Dec 2026, 15 of 18 settings lost money.
//! Ranking by funding is ranking by crowding: the book is short recent
//! winners, and a coin rising 6x in a week (ONE, 2026) takes most of a
//! k = 3 book. Not robust: edge unverified.

use super::long_short_momentum::on_schedule;
use super::portfolio;
use super::rebalance::{completes, one_quote};
use super::signed;
use crate::{Context, Params, Strategy, StrategyError, StrategyRegistration, exact_decimal};
use bot_core::{Candle, Decimal, InstrumentId, MarketEvent, Notional, Signal};
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};

const NAME: &str = "funding_spread";

const HOUR_MS: i64 = 3_600_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FundingSpreadParams {
    /// The universe ranked, perpetuals of one quote asset
    /// (`["binance-usdm:BTCUSDT", "binance-usdm:ETHUSDT", ...]`).
    coins: Vec<InstrumentId>,
    /// Coins per side; at least 1, and 2k ≤ coins.
    k: usize,
    /// Hours of funding summed for the ranking (`168` = a week); 1 to
    /// 8760.
    window_hours: i64,
    /// Rank and trade only on bars whose close is a multiple of this many
    /// bars since the epoch (`42` on 4h = weekly, Thursday 00:00 UTC, the
    /// epoch's weekday); default 1, every bar.
    #[serde(default = "every_bar")]
    rebalance_bars: i64,
    /// Gross notional across both sides (`"2000"`): each position gets
    /// capital / (2k). Notional, not margin.
    capital: Notional,
    /// Resize a held position only beyond this fraction of its target
    /// (`"0.2"`). In [0, 1).
    #[serde(deserialize_with = "exact_decimal")]
    band: Decimal,
    /// Fee per trade assumed; required, range-checked, unused in decisions.
    #[serde(deserialize_with = "exact_decimal")]
    fee: Decimal,
    /// Slippage per market trade assumed (bps); required, unused.
    #[serde(deserialize_with = "exact_decimal")]
    slippage_bps: Decimal,
}

fn every_bar() -> i64 {
    1
}

/// See the module docs.
pub struct FundingSpread {
    p: FundingSpreadParams,
    /// Settlements (ms, rate) per coin, oldest first, within the window of
    /// the newest one seen.
    rates: BTreeMap<InstrumentId, VecDeque<(i64, Decimal)>>,
    /// Set at `on_start` when the coins don't share one quote asset.
    stopped: bool,
}

impl FundingSpread {
    fn build(params: &Params) -> Result<Box<dyn Strategy>, StrategyError> {
        let p: FundingSpreadParams = params.parse(NAME)?;
        let bad = |reason: &str| {
            Err(StrategyError::Params {
                strategy: NAME.to_owned(),
                reason: reason.to_owned(),
            })
        };
        if let Err(e) = portfolio::check_coins(&p.coins, 2) {
            return bad(&e);
        }
        if p.k == 0 || 2 * p.k > p.coins.len() {
            return bad("k must be >= 1 with 2k <= coins");
        }
        if !(1..=8760).contains(&p.window_hours) {
            return bad("window_hours must be in 1..=8760");
        }
        if p.rebalance_bars < 1 {
            return bad("rebalance_bars must be >= 1");
        }
        if !p.capital.is_positive() {
            return bad("capital must be positive");
        }
        if p.band < Decimal::ZERO || p.band >= Decimal::ONE {
            return bad("band must be in [0, 1)");
        }
        if p.fee < Decimal::ZERO || p.fee >= Decimal::ONE {
            return bad("fee must be in [0, 1)");
        }
        if p.slippage_bps < Decimal::ZERO || p.slippage_bps >= Decimal::from(10_000) {
            return bad("slippage_bps must be in [0, 10000)");
        }
        Ok(Box::new(Self {
            p,
            rates: BTreeMap::new(),
            stopped: false,
        }))
    }

    fn window_ms(&self) -> i64 {
        self.p.window_hours * HOUR_MS
    }

    /// Keeps a settlement of a listed coin, dropping those out of the
    /// window it ends.
    fn record(&mut self, id: &InstrumentId, ts: i64, rate: Decimal) {
        if !self.p.coins.contains(id) {
            return;
        }
        let window = self.window_ms();
        push(self.rates.entry(id.clone()).or_default(), ts, rate, window);
    }

    /// Sum of `id`'s rates settled in (now − window, now]; `None` without
    /// one.
    fn carry(&self, id: &InstrumentId, now: i64) -> Option<Decimal> {
        let from = now - self.window_ms();
        let mut seen = false;
        let mut sum = Decimal::ZERO;
        for (t, r) in self.rates.get(id)? {
            if *t > from && *t <= now {
                seen = true;
                sum += *r;
            }
        }
        seen.then_some(sum)
    }

    /// Signed target units per coin, in `coins` order.
    fn targets(&self, ctx: &Context, now: i64) -> Vec<(InstrumentId, Decimal)> {
        let mut ranked = Vec::new();
        for id in &self.p.coins {
            if ctx.tradable(id)
                && ctx.delisting(id).is_none()
                && let Some(c) = self.carry(id, now)
            {
                ranked.push((id, c));
            }
        }
        // Stable, lowest funding first: equal sums keep listed order.
        ranked.sort_by_key(|a| a.1);
        let pairs = self.p.k.min(ranked.len() / 2);
        let each = self.p.capital.get() / Decimal::from(2 * self.p.k);
        let longs: Vec<_> = ranked[..pairs].iter().map(|(id, _)| *id).collect();
        let shorts: Vec<_> = ranked[ranked.len() - pairs..]
            .iter()
            .map(|(id, _)| *id)
            .collect();
        let mut out = Vec::new();
        for id in &self.p.coins {
            let (Some(inst), Some(last)) = (ctx.instrument(id), ctx.last_candle(id)) else {
                continue;
            };
            let sign = if longs.contains(&id) {
                Decimal::ONE
            } else if shorts.contains(&id) && inst.allows_short() {
                -Decimal::ONE
            } else {
                Decimal::ZERO
            };
            let units = if sign.is_zero() {
                Decimal::ZERO
            } else {
                match inst.qty_for(Notional::new(each), last.close) {
                    Ok(q) => sign * inst.round_qty(q).get(),
                    // Too small for the venue: leave this coin as it is.
                    Err(_) => continue,
                }
            };
            out.push((id.clone(), units));
        }
        out
    }

    fn decide(&mut self, ctx: &mut Context, c: &Candle) -> Vec<Signal> {
        if self.stopped
            || !self.p.coins.contains(&c.instrument)
            || !on_schedule(c, self.p.rebalance_bars)
            || !completes(ctx, c, self.p.coins.iter())
            || !portfolio::idle(ctx, &self.p.coins)
        {
            return Vec::new();
        }
        let now = c.close_time.as_millis();
        let mut signals = Vec::new();
        for (id, target) in self.targets(ctx, now) {
            // Risk refuses every order on a halted coin: wait for it.
            if ctx.halted(&id) {
                continue;
            }
            let (Some(inst), Some(last)) = (ctx.instrument(&id), ctx.last_candle(&id)) else {
                continue;
            };
            let held = signed::held(inst, ctx.position(&id).qty().get(), last);
            signals.extend(signed::step(inst, last, held, target, self.p.band));
        }
        // Reductions first: they free margin the openings need.
        signals.sort_by_key(|s| !matches!(s, Signal::Reduce { .. }));
        signals
    }
}

/// Appends a settlement and drops those `window` ms or more older than it.
fn push(q: &mut VecDeque<(i64, Decimal)>, ts: i64, rate: Decimal, window: i64) {
    q.push_back((ts, rate));
    while q.front().is_some_and(|(t, _)| *t <= ts - window) {
        q.pop_front();
    }
}

inventory::submit! {
    StrategyRegistration { name: NAME, build: FundingSpread::build }
}

impl Strategy for FundingSpread {
    fn name(&self) -> &str {
        NAME
    }

    fn on_start(&mut self, ctx: &mut Context) {
        self.stopped = !one_quote(ctx, &self.p.coins);
        if self.stopped {
            tracing::warn!(
                strategy = NAME,
                "coins missing or not sharing one quote asset: stopped"
            );
        }
    }

    fn on_event(&mut self, ctx: &mut Context, e: &MarketEvent) -> Vec<Signal> {
        match e {
            MarketEvent::Funding {
                instrument,
                rate,
                ts,
                ..
            } => {
                self.record(instrument, ts.as_millis(), *rate);
                Vec::new()
            }
            MarketEvent::Candle(c) => self.decide(ctx, c),
            _ => Vec::new(),
        }
    }

    /// The funding window per coin, rates as strings (exact).
    fn save_state(&self) -> Option<serde_json::Value> {
        let rates: serde_json::Map<String, serde_json::Value> = self
            .rates
            .iter()
            .map(|(id, q)| {
                let list = q
                    .iter()
                    .map(|(t, r)| serde_json::json!([t, r.to_string()]))
                    .collect();
                (id.to_string(), serde_json::Value::Array(list))
            })
            .collect();
        Some(serde_json::json!({ "v": super::STATE_VERSION, "rates": rates }))
    }

    /// Takes the saved windows of the listed coins (others dropped); a
    /// coin's window is trimmed to `window_hours` before its newest rate.
    fn restore_state(
        &mut self,
        state: serde_json::Value,
        _ctx: &Context,
    ) -> Result<(), StrategyError> {
        super::check_version(NAME, &state)?;
        let bad = || super::state_error(NAME, "bad rates");
        let saved = state["rates"].as_object().ok_or_else(bad)?;
        let window = self.window_ms();
        let mut rates = BTreeMap::new();
        for (id, list) in saved {
            let id: InstrumentId = id.parse().map_err(|_| bad())?;
            let mut q = VecDeque::new();
            for r in list.as_array().ok_or_else(bad)? {
                let t = r[0].as_i64().ok_or_else(bad)?;
                let rate = r[1]
                    .as_str()
                    .and_then(|s| Decimal::from_str_exact(s).ok())
                    .ok_or_else(bad)?;
                push(&mut q, t, rate, window);
            }
            if self.p.coins.contains(&id) {
                rates.insert(id, q);
            }
        }
        self.rates = rates;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::test_support::{btcusdt, candle};
    use crate::{build, driver, names};
    use bot_core::{
        Asset, AssetClass, Instrument, InstrumentSpec, OrderKind, Position, Price, Qty, Side, Size,
        Timestamp,
    };
    use rust_decimal_macros::dec;

    const SYMS: [&str; 4] = ["AAA", "BBB", "CCC", "DDD"];
    const H: i64 = 3_600_000;

    fn inst(sym: &str, perp: bool) -> Instrument {
        Instrument::new(InstrumentSpec {
            id: format!("binance:{sym}USDT").parse().unwrap(),
            base: Asset::new(sym).unwrap(),
            class: if perp {
                AssetClass::Perpetual
            } else {
                AssetClass::Spot
            },
            ..btcusdt().into()
        })
        .unwrap()
    }

    fn id(sym: &str) -> InstrumentId {
        format!("binance:{sym}USDT").parse().unwrap()
    }

    /// k = 1 over four coins, a 24 h window, capital 1000 → 500 per side.
    fn params(extra: &str) -> Params {
        Params::from_toml(&format!(
            r#"coins = ["binance:AAAUSDT", "binance:BBBUSDT", "binance:CCCUSDT", "binance:DDDUSDT"]
               k = 1
               window_hours = 24
               capital = "1000"
               band = "0.1"
               fee = "0.0005"
               slippage_bps = "2"
               {extra}"#
        ))
        .unwrap()
    }

    fn ctx(perp: bool) -> Context {
        driver::new(
            SYMS.iter().map(|s| inst(s, perp)).collect(),
            Params::default(),
            10,
        )
    }

    fn fund(s: &mut dyn Strategy, ctx: &mut Context, sym: &str, ts: i64, rate: Decimal) {
        let e = MarketEvent::Funding {
            instrument: id(sym),
            rate,
            mark: Price::new(dec!(100)),
            ts: Timestamp::from_millis(ts),
        };
        assert!(s.on_event(ctx, &e).is_empty());
    }

    /// Bar `i` (1h, closing at (i + 1) h − 1 ms) at these closes, in SYMS
    /// order; the signals of the last candle (the one completing it).
    fn bars(s: &mut dyn Strategy, ctx: &mut Context, i: i64, prices: [&str; 4]) -> Vec<Signal> {
        let mut out = Vec::new();
        for (sym, p) in SYMS.iter().zip(prices) {
            let c = Candle::new(bot_core::CandleSpec {
                instrument: id(sym),
                ..candle(i, p).into()
            })
            .unwrap();
            driver::set_now(ctx, c.close_time);
            driver::push_candle(ctx, c.clone());
            out = s.on_event(ctx, &MarketEvent::Candle(c));
        }
        out
    }

    fn hold(ctx: &mut Context, sym: &str, qty: Decimal, price: Decimal) {
        driver::set_position(
            ctx,
            Position::from_parts(
                id(sym),
                Qty::new(qty),
                Notional::new(qty * price),
                Notional::ZERO,
            )
            .unwrap(),
        );
    }

    fn submit(sym: &str, side: Side, q: Decimal) -> Signal {
        Signal::Submit {
            instrument: id(sym),
            side,
            size: Size::Base(Qty::new(q)),
            kind: OrderKind::Market,
        }
    }

    fn reduce(sym: &str, side: Side, q: Decimal) -> Signal {
        Signal::Reduce {
            instrument: id(sym),
            side,
            qty: Qty::new(q),
            kind: OrderKind::Market,
        }
    }

    /// One settlement each at 0 h: AAA 0.0003, BBB 0.0001, CCC 0.0001,
    /// DDD −0.0002.
    fn one_settlement_each(s: &mut dyn Strategy, c: &mut Context) {
        for (sym, r) in [
            ("AAA", dec!(0.0003)),
            ("BBB", dec!(0.0001)),
            ("CCC", dec!(0.0001)),
            ("DDD", dec!(-0.0002)),
        ] {
            fund(s, c, sym, 0, r);
        }
    }

    #[test]
    fn self_registers_and_checks_params() {
        assert!(names().contains(&NAME));
        assert_eq!(build(NAME, &params("")).unwrap().name(), NAME);
        let base = params("").parse::<toml::Table>("t").unwrap();
        for (key, value) in [
            ("k", toml::Value::Integer(0)),
            ("k", toml::Value::Integer(3)),
            ("window_hours", toml::Value::Integer(0)),
            ("window_hours", toml::Value::Integer(8761)),
            ("rebalance_bars", toml::Value::Integer(0)),
            ("band", toml::Value::String("1".into())),
            ("capital", toml::Value::String("0".into())),
        ] {
            let mut t = base.clone();
            t.insert(key.into(), value.clone());
            assert!(build(NAME, &Params::new(t)).is_err(), "{key} = {value}");
        }
    }

    /// No settlement seen: nothing ranks, nothing trades.
    #[test]
    fn nothing_without_funding() {
        let mut s = build(NAME, &params("")).unwrap();
        let mut c = ctx(true);
        s.on_start(&mut c);
        assert!(bars(s.as_mut(), &mut c, 0, ["100", "100", "100", "100"]).is_empty());
    }

    /// Highest funding AAA shorted, lowest DDD longed: 500 / 100 = 5 each
    /// (lot 1e-5); BBB and CCC flat.
    #[test]
    fn shorts_the_highest_funding_and_longs_the_lowest() {
        let mut s = build(NAME, &params("")).unwrap();
        let mut c = ctx(true);
        s.on_start(&mut c);
        one_settlement_each(s.as_mut(), &mut c);
        assert_eq!(
            bars(s.as_mut(), &mut c, 0, ["100", "100", "100", "125"]),
            [
                submit("AAA", Side::Sell, dec!(5)),
                // 500 / 125 = 4.
                submit("DDD", Side::Buy, dec!(4)),
            ]
        );
    }

    /// Spot can't short: only the long leg trades.
    #[test]
    fn spot_trades_only_the_long_leg() {
        let mut s = build(NAME, &params("")).unwrap();
        let mut c = ctx(false);
        s.on_start(&mut c);
        one_settlement_each(s.as_mut(), &mut c);
        assert_eq!(
            bars(s.as_mut(), &mut c, 0, ["100", "100", "100", "100"]),
            [submit("DDD", Side::Buy, dec!(5))]
        );
    }

    /// The ranking sums over the window, so a coin settling every 4 h
    /// (BBB: 0.0001 at 0 h and 4 h = 0.0002) outranks one settling every
    /// 8 h at a higher rate (AAA: 0.00015). A settlement leaves the ranking
    /// once 24 h or more older than the deciding close: CCC's 0.01 at 0 h
    /// counts at bar 23 (closing 24 h − 1 ms), not at bar 24 (25 h − 1 ms).
    #[test]
    fn sums_over_the_window_and_forgets_older_settlements() {
        let mut s = build(NAME, &params("")).unwrap();
        let mut c = ctx(true);
        s.on_start(&mut c);
        fund(s.as_mut(), &mut c, "CCC", 0, dec!(0.01));
        fund(s.as_mut(), &mut c, "AAA", 8 * H, dec!(0.00015));
        fund(s.as_mut(), &mut c, "BBB", 8 * H, dec!(0.0001));
        fund(s.as_mut(), &mut c, "BBB", 12 * H, dec!(0.0001));
        fund(s.as_mut(), &mut c, "DDD", 8 * H, dec!(0));
        // Bar 23: CCC (0.01) highest, DDD (0) lowest.
        assert_eq!(
            bars(s.as_mut(), &mut c, 23, ["100", "100", "100", "100"]),
            [
                submit("CCC", Side::Sell, dec!(5)),
                submit("DDD", Side::Buy, dec!(5)),
            ]
        );
        hold(&mut c, "CCC", dec!(-5), dec!(100));
        hold(&mut c, "DDD", dec!(5), dec!(100));
        // Bar 24: CCC has none left, so is unranked (flat: bought back
        // reduce-only, first); of the rest BBB (0.0002) is highest, DDD
        // stays the lowest and within its band.
        assert_eq!(
            bars(s.as_mut(), &mut c, 24, ["100", "100", "100", "100"]),
            [
                reduce("CCC", Side::Buy, dec!(5)),
                submit("BBB", Side::Sell, dec!(5)),
            ]
        );
    }

    /// rebalance_bars 2: bar i closes at (i + 1) bars since the epoch, so
    /// bar 0 doesn't decide and bar 1 does.
    #[test]
    fn decides_only_on_its_schedule() {
        let mut s = build(NAME, &params("rebalance_bars = 2")).unwrap();
        let mut c = ctx(true);
        s.on_start(&mut c);
        one_settlement_each(s.as_mut(), &mut c);
        assert!(bars(s.as_mut(), &mut c, 0, ["100", "100", "100", "100"]).is_empty());
        assert_eq!(
            bars(s.as_mut(), &mut c, 1, ["100", "100", "100", "100"]).len(),
            2
        );
    }

    /// Saved and restored into a fresh strategy, the windows decide alike;
    /// an unlisted coin's saved window is dropped, and a bad rate refused.
    #[test]
    fn the_funding_window_survives_a_restart() {
        let mut s = build(NAME, &params("")).unwrap();
        let mut c = ctx(true);
        s.on_start(&mut c);
        one_settlement_each(s.as_mut(), &mut c);
        let mut state = s.save_state().unwrap();
        assert_eq!(state["rates"]["binance:AAAUSDT"][0][1], "0.0003");
        state["rates"]["binance:ZZZUSDT"] = serde_json::json!([[0, "0.5"]]);
        let mut fresh = build(NAME, &params("")).unwrap();
        let mut c2 = ctx(true);
        fresh.on_start(&mut c2);
        fresh.restore_state(state.clone(), &c2).unwrap();
        assert_eq!(
            bars(fresh.as_mut(), &mut c2, 0, ["100", "100", "100", "100"]),
            bars(s.as_mut(), &mut c, 0, ["100", "100", "100", "100"]),
        );
        assert!(fresh.save_state().unwrap()["rates"]["binance:ZZZUSDT"].is_null());
        state["rates"]["binance:AAAUSDT"] = serde_json::json!([[0, 0.5]]);
        assert!(fresh.restore_state(state, &c2).is_err());
    }
}
