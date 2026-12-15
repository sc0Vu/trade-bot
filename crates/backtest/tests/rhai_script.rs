//! Acceptance test for script strategies: `strategies/sma_trend.rhai`
//! must give exactly the fills of the built-in `sma_trend` it ports, run
//! through the same engine and paper broker (fees, slippage, tick
//! rounding), on a long deterministic random walk with many round trips.
//! `strategies/regime_trend.rhai` (sma_trend gated by VIX and the S&P 500)
//! must fill like sma_trend while calm, never buy without fresh data or
//! while risk-off, and pass the lookahead check with its series.

#![cfg(feature = "rhai")]

mod common;

use bot_core::{Candle, CandleSpec, Fill, Interval, MarketEvent, Notional, Price, Qty, Timestamp};
use common::{Replay, Shared, paper};
use engine::EngineConfig;
use exchange::paper::{BpsSlippage, RateFee};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use strategy::Params;

const HOUR: i64 = 3_600_000;
const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../strategies/sma_trend.rhai"
);
const REGIME: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../strategies/regime_trend.rhai"
);
const DAY: i64 = 86_400_000;

/// `n` hourly BTC bars: a seeded walk of up to ±1.5% a bar, on the 0.01
/// tick, wicks up to 0.5% beyond open/close. No randomness at run time.
fn walk(n: i64) -> Vec<Candle> {
    let mut seed: u64 = 0x5eed;
    let mut next = move |m: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % m
    };
    let mut close = dec!(100);
    (0..n)
        .map(|i| {
            let open = close;
            let step = Decimal::from(next(301) as i64 - 150) / dec!(10000);
            close = (open * (Decimal::ONE + step)).round_dp(2);
            let top = open.max(close);
            let bottom = open.min(close);
            let high = (top * (Decimal::ONE + Decimal::from(next(51)) / dec!(10000))).round_dp(2);
            let low = (bottom * (Decimal::ONE - Decimal::from(next(51)) / dec!(10000))).round_dp(2);
            Candle::new(CandleSpec {
                instrument: "binance:BTCUSDT".parse().unwrap(),
                interval: Interval::H1,
                open_time: Timestamp::from_millis(i * HOUR),
                close_time: Timestamp::from_millis(i * HOUR + HOUR - 1),
                open: Price::new(open),
                high: Price::new(high),
                low: Price::new(low),
                close: Price::new(close),
                volume: Qty::new(dec!(1)),
                quote_volume: Notional::new(close),
            })
            .unwrap()
        })
        .collect()
}

async fn fills(strategy: &str, params: &Params, candles: &[Candle]) -> Vec<Fill> {
    fills_with(strategy, params, candles, Vec::new()).await
}

/// [`fills`] with `extra` events merged in by time (before a candle of the
/// same time).
async fn fills_with(
    strategy: &str,
    params: &Params,
    candles: &[Candle],
    extra: Vec<MarketEvent>,
) -> Vec<Fill> {
    // Instrument reference data (tick 0.01, lot 0.00001) from a fixture.
    let dir = backtest::DataDir::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/sma_trend"
    ));
    let ids = vec!["binance:BTCUSDT".parse().unwrap()];
    let cached = backtest::BacktestProvider::from_cache(
        &dir,
        &ids,
        Interval::H1,
        Timestamp::from_millis(0),
        Timestamp::from_millis(HOUR),
        backtest::PaperConfig {
            fees: RateFee::zero(),
            slippage: BpsSlippage::zero(),
            initial_cash: Notional::new(dec!(1)),
        },
    )
    .unwrap();
    let instruments = cached.instruments().to_vec();
    let provider = Replay {
        instruments: instruments.clone(),
        events: {
            let mut e = extra;
            e.extend(candles.iter().cloned().map(MarketEvent::Candle));
            e.sort_by_key(MarketEvent::ts);
            e
        },
        broker: Shared(paper(&instruments), ""),
    };
    let config = EngineConfig {
        whitelist: ids,
        history_len: 60,
        ..Default::default()
    };
    let mut s = strategy::build(strategy, params).unwrap();
    engine::run(&provider, s.as_mut(), params.clone(), &config)
        .await
        .unwrap()
        .fills
}

#[tokio::test]
async fn sma_trend_script_fills_like_the_builtin() {
    let candles = walk(2000);
    for (period, band) in [(3, "0"), (20, "0.002"), (50, "0.01")] {
        let common = format!(
            "coin = \"binance:BTCUSDT\"\nsma_period = {period}\nquote_amount = \"1000\"\n\
             band_pct = \"{band}\"\nfee = \"0.001\"\nslippage_bps = \"10\""
        );
        let native = fills("sma_trend", &Params::from_toml(&common).unwrap(), &candles).await;
        let scripted = fills(
            "rhai",
            &Params::from_toml(&format!("script = {SCRIPT:?}\n{common}")).unwrap(),
            &candles,
        )
        .await;
        assert!(
            native.len() >= 10,
            "period {period}: only {} fills, too few to compare",
            native.len()
        );
        assert_eq!(scripted, native, "period {period}, band {band}");
    }
}

/// Daily values of `series` for `days`, each known the next day at 14:00
/// UTC (as FRED posts the morning after).
fn daily(
    series: &str,
    days: std::ops::Range<i64>,
    value: impl Fn(i64) -> Decimal,
) -> Vec<MarketEvent> {
    days.map(|d| {
        MarketEvent::Indicator(
            bot_core::IndicatorValue::new(bot_core::IndicatorSpec {
                series: series.parse().unwrap(),
                day: Timestamp::from_millis(d * DAY),
                value: value(d),
                known_at: Timestamp::from_millis((d + 1) * DAY + 14 * HOUR),
            })
            .unwrap(),
        )
    })
    .collect()
}

/// When the value of `day` becomes known in [`daily`].
fn known(day: i64) -> i64 {
    (day + 1) * DAY + 14 * HOUR
}

const COSTS: &str = "quote_amount = \"1000\"\nfee = \"0.001\"\nslippage_bps = \"10\"";

fn regime_params() -> Params {
    Params::from_toml(&format!(
        "script = {REGIME:?}\ncoin = \"binance:BTCUSDT\"\nsma_period = 20\n\
         vix_max = \"25\"\nsp500_days = 5\nmax_age_days = 5\n{COSTS}"
    ))
    .unwrap()
}

/// S&P rising every day: always at or above its own average.
fn rising_spx(days: std::ops::Range<i64>) -> Vec<MarketEvent> {
    daily("sp500", days, |d| Decimal::from(4000 + d))
}

/// VIX 15 and a rising S&P every day: never risk-off, so the gate is
/// always open and the script must decide exactly as sma_trend (band 0).
#[tokio::test]
async fn regime_trend_fills_like_sma_trend_while_calm() {
    let candles = walk(2000);
    let mut events = daily("vix", -10..84, |_| dec!(15));
    events.extend(rising_spx(-10..84));
    let native = fills(
        "sma_trend",
        &Params::from_toml(&format!(
            "coin = \"binance:BTCUSDT\"\nsma_period = 20\nband_pct = \"0\"\n{COSTS}"
        ))
        .unwrap(),
        &candles,
    )
    .await;
    let gated = fills_with("rhai", &regime_params(), &candles, events).await;
    assert!(native.len() >= 10, "only {} fills", native.len());
    assert_eq!(gated, native);
}

/// The optional term-structure gate (`vix_term_max = "1"`): VIX 15 over
/// VIX3M 20 (0.75, upward-sloping) leaves the gate open, so fills are
/// sma_trend's; VIX3M 12 (VIX/VIX3M 1.25, inverted) every day closes it:
/// no buy; the gate asked for but no VIX3M delivered: no buy either.
#[tokio::test]
async fn regime_trend_term_gate_closes_on_an_inverted_vix_curve() {
    let candles = walk(2000);
    let params = Params::from_toml(&format!(
        "script = {REGIME:?}\ncoin = \"binance:BTCUSDT\"\nsma_period = 20\n\
         vix_max = \"25\"\nvix_term_max = \"1\"\nsp500_days = 5\nmax_age_days = 5\n{COSTS}"
    ))
    .unwrap();
    let base = || {
        let mut e = daily("vix", -10..84, |_| dec!(15));
        e.extend(rising_spx(-10..84));
        e
    };
    let native = fills(
        "sma_trend",
        &Params::from_toml(&format!(
            "coin = \"binance:BTCUSDT\"\nsma_period = 20\nband_pct = \"0\"\n{COSTS}"
        ))
        .unwrap(),
        &candles,
    )
    .await;
    let mut calm = base();
    calm.extend(daily("vix3m", -10..84, |_| dec!(20)));
    assert_eq!(fills_with("rhai", &params, &candles, calm).await, native);

    let mut inverted = base();
    inverted.extend(daily("vix3m", -10..84, |_| dec!(12)));
    let none = fills_with("rhai", &params, &candles, inverted).await;
    assert!(none.is_empty(), "{none:?}");

    let missing = fills_with("rhai", &params, &candles, base()).await;
    assert!(missing.is_empty(), "{missing:?}");
}

/// No series delivered: no buy, ever (missing data is risk-off).
#[tokio::test]
async fn regime_trend_never_buys_without_data() {
    let gated = fills_with("rhai", &regime_params(), &walk(2000), Vec::new()).await;
    assert!(gated.is_empty(), "{gated:?}");
}

/// VIX 40 on days 30–40 (else 15), and VIX stops after day 60. Fills up to
/// the first risk-off reading are sma_trend's; no buy is decided while the
/// 40s are the newest known value, nor once VIX's newest day is over 5
/// days old (day 60 + 5 days); a holding at either moment is sold at the
/// next bar's open.
#[tokio::test]
async fn regime_trend_stays_out_while_risk_off_or_stale() {
    let candles = walk(2000);
    let mut events = daily("vix", -10..61, |d| {
        if (30..=40).contains(&d) {
            dec!(40)
        } else {
            dec!(15)
        }
    });
    events.extend(rising_spx(-10..84));
    let native = fills(
        "sma_trend",
        &Params::from_toml(&format!(
            "coin = \"binance:BTCUSDT\"\nsma_period = 20\nband_pct = \"0\"\n{COSTS}"
        ))
        .unwrap(),
        &candles,
    )
    .await;
    let gated = fills_with("rhai", &regime_params(), &candles, events).await;

    let off = known(30);
    let before = |f: &&Fill| f.ts.as_millis() <= off;
    assert_eq!(
        gated.iter().filter(before).collect::<Vec<_>>(),
        native.iter().filter(before).collect::<Vec<_>>()
    );
    // A buy filling at t was decided at the bar closing t − 1.
    let decided = |f: &Fill| f.ts.as_millis() - 1;
    let risk_off = off..known(41);
    let stale = 60 * DAY + 5 * DAY + 1;
    for f in gated.iter().filter(|f| f.side == bot_core::Side::Buy) {
        let t = decided(f);
        assert!(!risk_off.contains(&t), "buy decided at {t} while VIX 40");
        assert!(t < stale, "buy decided at {t} on stale VIX");
    }
    // Long when a window starts → sold at the open after the first bar
    // closing in it.
    let mut forced = 0;
    for start in [off, stale] {
        let held =
            gated
                .iter()
                .filter(|f| f.ts.as_millis() <= start)
                .fold(Decimal::ZERO, |q, f| match f.side {
                    bot_core::Side::Buy => q + f.qty.get(),
                    bot_core::Side::Sell => q - f.qty.get(),
                });
        let first_close = candles
            .iter()
            .map(|c| c.close_time.as_millis())
            .find(|t| *t >= start)
            .unwrap();
        let next = gated.iter().find(|f| f.ts.as_millis() > start);
        if held > Decimal::ZERO {
            let f = next.expect("a sale");
            assert_eq!(f.side, bot_core::Side::Sell);
            assert_eq!(f.ts.as_millis(), first_close + 1);
            forced += 1;
        }
    }
    assert!(
        forced >= 1,
        "no window opened while long: the sale is untested"
    );
    assert!(gated.len() < native.len());
}

/// The lookahead check with the series: values known after each cut are
/// doubled (VIX 15 → 30 crosses `vix_max`), and the script's decisions up
/// to the cut don't change.
#[tokio::test]
async fn regime_trend_passes_the_lookahead_check_with_its_series() {
    let candles = walk(600);
    let mut events = daily("vix", -10..26, |_| dec!(15));
    events.extend(rising_spx(-10..26));
    let dir = backtest::DataDir::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/sma_trend"
    ));
    let ids: Vec<bot_core::InstrumentId> = vec!["binance:BTCUSDT".parse().unwrap()];
    let paper = || backtest::PaperConfig {
        fees: RateFee::zero(),
        slippage: BpsSlippage::zero(),
        initial_cash: Notional::new(dec!(100000)),
    };
    let instruments = backtest::BacktestProvider::from_cache(
        &dir,
        &ids,
        Interval::H1,
        Timestamp::from_millis(0),
        Timestamp::from_millis(HOUR),
        paper(),
    )
    .unwrap()
    .instruments()
    .to_vec();
    let params = regime_params();
    let r = backtest::check_lookahead_with_events(
        &instruments,
        &candles,
        &events,
        paper(),
        &|_| strategy::build("rhai", &params),
        &params,
        &EngineConfig {
            whitelist: ids.clone(),
            history_len: 60,
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap();
    assert!(r.future_mattered);
}
