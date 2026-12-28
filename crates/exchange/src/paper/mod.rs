//! Simulated execution: [`PaperBroker`] plus the models it is built from.
//!
//! The broker holds a [`FillModel`] (whether and at what price an order
//! fills against a candle), a [`SlippageModel`] (how much worse than that the
//! price really is) and a [`FeeModel`] (what the venue charges). Each is a
//! trait object, so the fill assumptions can be swapped without touching
//! the engine or strategies. Defaults: [`NextOpenFillModel`],
//! [`BpsSlippage`], [`RateFee`].

mod account;
mod broker;
mod fee;
mod fill_model;
mod perp;
mod slippage;

pub use account::{MarginAccount, PaperAccount, SavedTerms, SpotAccount, SpotCash, TOLERANCE};
pub use broker::{OrderGate, PaperBroker};
pub use fee::{FeeAsset, FeeModel, FeeRule, FeeTable, FlatFee, RateFee};
pub use fill_model::{
    Decision, Execution, FillModel, NextOpenFillModel, OrderState, TouchFillModel, VolumeFillModel,
};
pub use perp::{PerpPaperBroker, PerpTerms};
pub(crate) use slippage::us_daylight_saving;
pub use slippage::{BpsSlippage, SlippageModel, UsSession, new_york_behind_utc_hours};

#[cfg(test)]
pub(crate) mod test_support {
    use bot_core::{
        Asset, AssetClass, Candle, CandleSpec, Instrument, InstrumentSpec, Interval, Notional,
        Price, Qty, Timestamp,
    };
    use rust_decimal_macros::dec;

    pub const HOUR: i64 = 3_600_000;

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

    /// The `i`th 1h BTCUSDT candle with prices given as strings: `[o, h, l, c]`.
    pub fn candle(i: i64, ohlc: [&str; 4]) -> Candle {
        let [o, h, l, c] = ohlc.map(|s| s.parse::<Price>().unwrap());
        Candle::new(CandleSpec {
            instrument: btcusdt().id.clone(),
            interval: Interval::H1,
            open_time: Timestamp::from_millis(i * HOUR),
            close_time: Timestamp::from_millis(i * HOUR + HOUR - 1),
            open: o,
            high: h,
            low: l,
            close: c,
            volume: Qty::new(dec!(1)),
            quote_volume: Notional::new(c.get()),
        })
        .unwrap()
    }
}
