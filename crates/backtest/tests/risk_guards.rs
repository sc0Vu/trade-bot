//! The engine's risk guards through the backtest provider: the same
//! refusals and exits as the engine's own tests (TestProvider), so a
//! backtest refuses what a live run refuses (invariant 3).
//!
//! 1h flat bars, no fees or slippage, 10000 cash: every number is plain
//! arithmetic.

use backtest::{BacktestProvider, PaperConfig};
use bot_core::{
    Asset, AssetClass, Candle, CandleSpec, Decimal, Instrument, InstrumentId, InstrumentSpec,
    Interval, Notional, OrderKind, Price, Qty, Side, Signal, Size, Timestamp,
};
use engine::{DailyLoss, EngineConfig, RunReport};
use exchange::paper::{BpsSlippage, RateFee};
use rust_decimal_macros::dec;
use strategy::{Context, Params, Strategy};

const HOUR: i64 = 3_600_000;

fn inst(symbol: &str, base: &str) -> Instrument {
    Instrument::new(InstrumentSpec {
        id: format!("binance:{symbol}").parse().unwrap(),
        class: AssetClass::Spot,
        base: Asset::new(base).unwrap(),
        quote: Asset::new("USDT").unwrap(),
        tick_size: Price::new(dec!(0.01)),
        lot_size: Qty::new(dec!(0.00001)),
        min_qty: Qty::new(dec!(0.00001)),
        min_notional: Notional::new(dec!(5)),
        max_open_orders: None,
        max_open_stops: None,
        price_band: None,
    })
    .unwrap()
}

fn bar(i: &Instrument, n: i64, px: &str) -> Candle {
    let p: Price = px.parse().unwrap();
    Candle::new(CandleSpec {
        instrument: i.id.clone(),
        interval: Interval::H1,
        open_time: Timestamp::from_millis(n * HOUR),
        close_time: Timestamp::from_millis((n + 1) * HOUR - 1),
        open: p,
        high: p,
        low: p,
        close: p,
        volume: Qty::new(dec!(1)),
        quote_volume: Notional::new(p.get()),
    })
    .unwrap()
}

fn provider(instruments: Vec<Instrument>, candles: Vec<Candle>) -> BacktestProvider {
    BacktestProvider::new(
        instruments,
        candles,
        PaperConfig {
            fees: RateFee::zero(),
            slippage: BpsSlippage::zero(),
            initial_cash: Notional::new(dec!(10000)),
        },
    )
}

/// Emits, at the candle of `on` opening at hour n, the signals listed
/// for n.
struct Scripted {
    on: InstrumentId,
    script: Vec<(i64, Signal)>,
}

impl Strategy for Scripted {
    fn name(&self) -> &str {
        "scripted"
    }
    fn on_candle(&mut self, _: &mut Context, c: &Candle) -> Vec<Signal> {
        if c.instrument != self.on {
            return vec![];
        }
        let n = c.open_time.as_millis() / HOUR;
        self.script
            .iter()
            .filter(|(k, _)| *k == n)
            .map(|(_, s)| s.clone())
            .collect()
    }
}

fn market(id: &InstrumentId, side: Side, qty: Decimal) -> Signal {
    Signal::Submit {
        instrument: id.clone(),
        side,
        size: Size::Base(Qty::new(qty)),
        kind: OrderKind::Market,
    }
}

fn fills_by_hour(r: &RunReport) -> Vec<(i64, String, Side, Decimal, Decimal)> {
    r.fills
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
        .collect()
}

/// The engine test's day (`the_daily_loss_limit_refuses_openings_for_the_
/// rest_of_the_day`), here through the backtest provider: BTC 100, 100,
/// 95, then 90 to hour 25; limit 100. 10 bought at hour 1 (100); P&L −100
/// at hour 3 = limit: the buys at hours 3 and 23 refused, the sale of 5
/// at hour 4 filled at hour 5 (90), the day-1 buy (baseline −100) at hour
/// 25 (90). With `flatten` the engine sells the 10 at hour 4 instead.
#[tokio::test]
async fn the_daily_loss_limit_refuses_and_flattens_alike_in_a_backtest() {
    let btc = inst("BTCUSDT", "BTC");
    let mut candles = vec![bar(&btc, 0, "100"), bar(&btc, 1, "100"), bar(&btc, 2, "95")];
    candles.extend((3..26).map(|n| bar(&btc, n, "90")));
    let p = provider(vec![btc.clone()], candles);
    let id = btc.id.clone();
    let (buy, sell) = (Side::Buy, Side::Sell);
    let btc_s = || "BTCUSDT".to_string();
    for flatten in [false, true] {
        let mut script = vec![
            (0, market(&id, buy, dec!(10))),
            (3, market(&id, buy, dec!(1))),
            (23, market(&id, buy, dec!(1))),
            (24, market(&id, buy, dec!(1))),
        ];
        if !flatten {
            script.push((4, market(&id, sell, dec!(5))));
        }
        let mut s = Scripted {
            on: id.clone(),
            script,
        };
        let config = EngineConfig {
            whitelist: vec![id.clone()],
            history_len: 10,
            daily_loss: Some(DailyLoss {
                limit: Notional::new(dec!(100)),
                flatten,
            }),
            ..Default::default()
        };
        let r = engine::run(&p, &mut s, Params::default(), &config)
            .await
            .unwrap();
        let middle = if flatten {
            (4, btc_s(), sell, dec!(10), dec!(90))
        } else {
            (5, btc_s(), sell, dec!(5), dec!(90))
        };
        assert_eq!(
            fills_by_hour(&r),
            vec![
                (1, btc_s(), buy, dec!(10), dec!(100)),
                middle,
                (25, btc_s(), buy, dec!(1), dec!(90)),
            ],
            "flatten {flatten}"
        );
        let refused: Vec<i64> = r
            .rejections
            .iter()
            .map(|j| (j.at.unwrap().as_millis() + 1) / HOUR - 1)
            .collect();
        assert_eq!(refused, vec![3, 23], "flatten {flatten}");
    }
}

/// The engine test's stopped coin (`the_stale_guard_refuses_openings_on_
/// a_coin_whose_bars_stopped`) through the backtest provider: limit 2
/// bars, BTC bars 0..7 at 100, ETH bars 0..2 at 10. ETH buy at BTC bar 1
/// filled at ETH bar 2's open (10); at bar 4 (2 h old) allowed; at bar 5
/// (3 h) refused while the BTC buy (filled at bar 6, 100) and the ETH sale
/// go. (A backtest CLI run would have cut ETH at its gap first:
/// `cut_at_gaps`; the guard is what a live feed that stopped meets.)
#[tokio::test]
async fn the_stale_guard_refuses_alike_in_a_backtest() {
    let (btc, eth) = (inst("BTCUSDT", "BTC"), inst("ETHUSDT", "ETH"));
    let mut candles: Vec<Candle> = (0..7).map(|n| bar(&btc, n, "100")).collect();
    candles.extend((0..3).map(|n| bar(&eth, n, "10")));
    let p = provider(vec![btc.clone(), eth.clone()], candles);
    let (b, e) = (btc.id.clone(), eth.id.clone());
    let mut s = Scripted {
        on: b.clone(),
        script: vec![
            (1, market(&e, Side::Buy, dec!(1))),
            (4, market(&e, Side::Buy, dec!(1))),
            (5, market(&e, Side::Buy, dec!(1))),
            (5, market(&b, Side::Buy, dec!(1))),
            (5, market(&e, Side::Sell, dec!(1))),
        ],
    };
    let config = EngineConfig {
        whitelist: vec![b.clone(), e.clone()],
        history_len: 10,
        stale_after_bars: Some(2),
        ..Default::default()
    };
    let r = engine::run(&p, &mut s, Params::default(), &config)
        .await
        .unwrap();
    assert_eq!(
        fills_by_hour(&r),
        vec![
            (2, "ETHUSDT".to_string(), Side::Buy, dec!(1), dec!(10)),
            (6, "BTCUSDT".to_string(), Side::Buy, dec!(1), dec!(100)),
        ]
    );
    assert_eq!(r.rejections.len(), 1, "{:?}", r.rejections);
    assert_eq!(
        r.rejections[0].at,
        Some(Timestamp::from_millis(6 * HOUR - 1))
    );
    assert!(r.rejections[0].reason.contains("stale_after_bars"));
    assert_eq!(r.placed.len(), 4);
}
