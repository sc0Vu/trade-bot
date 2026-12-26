//! Strategies shipped with the bot. Each file registers itself.

use crate::StrategyError;

/// State format version of the built-in strategies' `save_state`.
pub(crate) const STATE_VERSION: u64 = 1;

/// `save_state` for a strategy whose decisions depend only on history and
/// positions (both rebuilt on restart): nothing to carry but the version.
pub(crate) fn stateless_save() -> Option<serde_json::Value> {
    Some(serde_json::json!({ "v": STATE_VERSION }))
}

/// `restore_state` for such a strategy: accepts its own version only.
pub(crate) fn stateless_restore(
    name: &str,
    state: &serde_json::Value,
) -> Result<(), StrategyError> {
    check_version(name, state)
}

/// Refuses state saved in another format version.
pub(crate) fn check_version(name: &str, state: &serde_json::Value) -> Result<(), StrategyError> {
    match state["v"].as_u64() {
        Some(STATE_VERSION) => Ok(()),
        v => Err(state_error(
            name,
            format!("format version {v:?}, expected {STATE_VERSION}"),
        )),
    }
}

pub(crate) fn state_error(name: &str, reason: impl ToString) -> StrategyError {
    StrategyError::State {
        strategy: name.to_owned(),
        reason: reason.to_string(),
    }
}

pub mod atr_breakout;
pub mod avwap;
pub mod bollinger_reversion;
pub mod buy_and_hold;
mod calendar;
pub mod dca;
pub mod donchian_breakout;
pub mod dual_ma_cross;
pub mod funding_carry;
pub mod funding_spread;
pub mod grid;
pub mod ichimoku;
mod long_flat;
pub mod long_short_momentum;
pub mod macd_cross;
pub mod momentum_rotation;
pub mod pair_reversion;
mod portfolio;
pub mod ratio_hop;
pub mod rebalance;
pub mod risk_parity;
pub mod rsi_reversion;
mod signed;
pub mod sma_long_short;
pub mod sma_trend;
pub mod stochastic;
pub mod supertrend;
pub mod top_k_momentum;
pub mod trailing_stop;
pub mod tsmom;
pub mod tsmom_long_short;
pub mod turn_of_month;
pub mod vol_target;
pub mod volatility_breakout;

#[cfg(test)]
pub(crate) mod test_support {
    use bot_core::{
        Asset, AssetClass, Candle, CandleSpec, Instrument, InstrumentSpec, Interval, Notional,
        Price, Qty, Timestamp,
    };
    use rust_decimal_macros::dec;

    pub fn btcusdt() -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "binance:BTCUSDT".parse().unwrap(),
            class: AssetClass::Spot,
            base: Asset::new("BTC").unwrap(),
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

    /// The `i`th 1h BTCUSDT candle, flat at `price`.
    pub fn candle(i: i64, price: &str) -> Candle {
        let p: Price = price.parse().unwrap();
        let open = i * 3_600_000;
        Candle::new(CandleSpec {
            instrument: btcusdt().id.clone(),
            interval: Interval::H1,
            open_time: Timestamp::from_millis(open),
            close_time: Timestamp::from_millis(open + 3_599_999),
            open: p,
            high: p,
            low: p,
            close: p,
            volume: Qty::new(dec!(1)),
            quote_volume: Notional::new(p.get()),
        })
        .unwrap()
    }
}
