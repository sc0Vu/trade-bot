use bot_core::{Decimal, Fee, Instrument, InstrumentId, Liquidity, Notional, Price, Qty, Side};
use std::collections::BTreeMap;

/// What the venue charges for one fill.
pub trait FeeModel: Send + Sync {
    fn fee(
        &self,
        instrument: &Instrument,
        side: Side,
        qty: Qty,
        price: Price,
        liquidity: Liquidity,
    ) -> Fee;
}

/// Which asset a [`RateFee`] is charged in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeeAsset {
    /// The asset received: base on a buy, quote on a sell. Binance spot's
    /// default (no BNB discount).
    Received,
    /// Always quote.
    Quote,
}

/// Fee as a fraction of the traded amount, by liquidity. Not rounded: the
/// exact rate times the amount, so the backtest never under-charges by
/// rounding.
#[derive(Clone, Copy, Debug)]
pub struct RateFee {
    maker: Decimal,
    taker: Decimal,
    asset: FeeAsset,
}

impl RateFee {
    /// Rates as fractions (`0.001` = 0.1%). `None` unless both are in
    /// `[0, 1)`: a negative fee would be a hidden rebate edge, and a fee of
    /// 100% or more would consume the whole fill.
    pub fn new(maker: Decimal, taker: Decimal, asset: FeeAsset) -> Option<Self> {
        let ok = |r: Decimal| r >= Decimal::ZERO && r < Decimal::ONE;
        (ok(maker) && ok(taker)).then_some(Self {
            maker,
            taker,
            asset,
        })
    }

    pub fn zero() -> Self {
        Self {
            maker: Decimal::ZERO,
            taker: Decimal::ZERO,
            asset: FeeAsset::Quote,
        }
    }
}

impl FeeModel for RateFee {
    fn fee(
        &self,
        instrument: &Instrument,
        side: Side,
        qty: Qty,
        price: Price,
        liquidity: Liquidity,
    ) -> Fee {
        let rate = match liquidity {
            Liquidity::Maker => self.maker,
            Liquidity::Taker => self.taker,
        };
        let on_quote = || Fee::Quote(instrument.notional(qty, price) * rate);
        match (self.asset, side) {
            (FeeAsset::Received, Side::Buy) => Fee::Base(qty * rate),
            (FeeAsset::Received, Side::Sell) | (FeeAsset::Quote, _) => on_quote(),
        }
    }
}

impl Default for RateFee {
    fn default() -> Self {
        Self::zero()
    }
}

/// A fixed amount of quote per fill, whatever its size: eToro charges $1
/// for each stock or ETF order (the what-if `costs` endpoint answers
/// `transactionFee` 1.0 at any amount). The paper brokers fill an order
/// whole, so per fill is per order; a venue that splits an order into many
/// fills would charge less than this model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlatFee {
    per_fill: Notional,
}

impl FlatFee {
    /// `None` for a negative amount (a hidden rebate edge).
    pub fn new(per_fill: Notional) -> Option<Self> {
        (!per_fill.is_negative()).then_some(Self { per_fill })
    }
}

impl FeeModel for FlatFee {
    fn fee(&self, _: &Instrument, _: Side, _: Qty, _: Price, _: Liquidity) -> Fee {
        Fee::Quote(self.per_fill)
    }
}

/// One instrument's fee: a rate of the amount or a flat amount per fill.
#[derive(Clone, Copy, Debug)]
pub enum FeeRule {
    Rate(RateFee),
    Flat(FlatFee),
}

impl FeeRule {
    /// The same fee × `k` (a rate's maker and taker, a flat amount): what
    /// a cost-sensitivity backtest charges. `None` if `k` is negative or a
    /// rate would reach 100%.
    pub fn scaled(&self, k: Decimal) -> Option<Self> {
        if k < Decimal::ZERO {
            return None;
        }
        Some(match self {
            FeeRule::Rate(r) => FeeRule::Rate(RateFee::new(r.maker * k, r.taker * k, r.asset)?),
            FeeRule::Flat(f) => FeeRule::Flat(FlatFee::new(Notional::new(f.per_fill.get() * k))?),
        })
    }
}

impl FeeModel for FeeRule {
    fn fee(&self, i: &Instrument, side: Side, qty: Qty, price: Price, l: Liquidity) -> Fee {
        match self {
            FeeRule::Rate(r) => r.fee(i, side, qty, price, l),
            FeeRule::Flat(f) => f.fee(i, side, qty, price, l),
        }
    }
}

/// Fees per instrument, with a default for the rest: one universe can mix
/// fee structures (eToro: $1 per stock order, a rate on crypto).
#[derive(Clone, Debug)]
pub struct FeeTable {
    default: FeeRule,
    by_instrument: BTreeMap<InstrumentId, FeeRule>,
}

impl FeeTable {
    /// Every instrument charged `default`.
    pub fn new(default: FeeRule) -> Self {
        Self {
            default,
            by_instrument: BTreeMap::new(),
        }
    }

    /// `id` charged `rule` instead of the default.
    pub fn with(mut self, id: InstrumentId, rule: FeeRule) -> Self {
        self.by_instrument.insert(id, rule);
        self
    }
}

impl FeeModel for FeeTable {
    fn fee(&self, i: &Instrument, side: Side, qty: Qty, price: Price, l: Liquidity) -> Fee {
        self.by_instrument
            .get(&i.id)
            .unwrap_or(&self.default)
            .fee(i, side, qty, price, l)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::test_support::btcusdt;
    use bot_core::Notional;
    use rust_decimal_macros::dec;

    fn binance() -> RateFee {
        RateFee::new(dec!(0.001), dec!(0.001), FeeAsset::Received).unwrap()
    }

    #[test]
    fn received_asset_fee_like_binance() {
        let (i, q, p) = (btcusdt(), Qty::new(dec!(10)), Price::new(dec!(101)));
        // Buy 10 BTC: 0.1% of 10 = 0.01 BTC.
        assert_eq!(
            binance().fee(&i, Side::Buy, q, p, Liquidity::Taker),
            Fee::Base(Qty::new(dec!(0.01)))
        );
        // Sell 10 BTC at 101: 0.1% of 1010 = 1.01 USDT.
        assert_eq!(
            binance().fee(&i, Side::Sell, q, p, Liquidity::Taker),
            Fee::Quote(Notional::new(dec!(1.01)))
        );
    }

    #[test]
    fn quote_asset_and_maker_rate() {
        let f = RateFee::new(dec!(0.0002), dec!(0.001), FeeAsset::Quote).unwrap();
        let (i, q, p) = (btcusdt(), Qty::new(dec!(10)), Price::new(dec!(101)));
        // Maker 0.02% of 1010 = 0.202 USDT.
        assert_eq!(
            f.fee(&i, Side::Buy, q, p, Liquidity::Maker),
            Fee::Quote(Notional::new(dec!(0.202)))
        );
    }

    /// × 2: 0.02% / 0.1% → 0.04% / 0.2% (asset kept), $1 → $2; × 0 = free;
    /// a rate scaled to 100% or a negative factor refused.
    #[test]
    fn a_fee_scales_by_a_factor() {
        let (i, q, p) = (btcusdt(), Qty::new(dec!(10)), Price::new(dec!(101)));
        let r = FeeRule::Rate(RateFee::new(dec!(0.0002), dec!(0.001), FeeAsset::Received).unwrap());
        let two = r.scaled(dec!(2)).unwrap();
        assert_eq!(
            two.fee(&i, Side::Buy, q, p, Liquidity::Maker),
            Fee::Base(Qty::new(dec!(0.004)))
        );
        assert_eq!(
            two.fee(&i, Side::Sell, q, p, Liquidity::Taker),
            Fee::Quote(Notional::new(dec!(2.02)))
        );
        assert_eq!(
            r.scaled(dec!(0))
                .unwrap()
                .fee(&i, Side::Sell, q, p, Liquidity::Taker),
            Fee::Quote(Notional::new(dec!(0)))
        );
        let flat = FeeRule::Flat(FlatFee::new(Notional::new(dec!(1))).unwrap());
        assert_eq!(
            flat.scaled(dec!(2))
                .unwrap()
                .fee(&i, Side::Buy, q, p, Liquidity::Taker),
            Fee::Quote(Notional::new(dec!(2)))
        );
        assert!(r.scaled(dec!(1000)).is_none());
        assert!(r.scaled(dec!(-1)).is_none());
    }

    #[test]
    fn rates_must_be_in_unit_interval() {
        assert!(RateFee::new(dec!(-0.001), dec!(0.001), FeeAsset::Quote).is_none());
        assert!(RateFee::new(dec!(0.001), dec!(1), FeeAsset::Quote).is_none());
    }

    #[test]
    fn flat_fee_ignores_size_and_liquidity() {
        let f = FlatFee::new(Notional::new(dec!(1))).unwrap();
        let i = btcusdt();
        for (q, l) in [
            (dec!(0.001), Liquidity::Taker),
            (dec!(50), Liquidity::Maker),
        ] {
            assert_eq!(
                f.fee(&i, Side::Buy, Qty::new(q), Price::new(dec!(101)), l),
                Fee::Quote(Notional::new(dec!(1)))
            );
        }
        assert!(FlatFee::new(Notional::new(dec!(-1))).is_none());
    }

    #[test]
    fn table_picks_the_instruments_rule_else_the_default() {
        let flat = FeeRule::Flat(FlatFee::new(Notional::new(dec!(1))).unwrap());
        let rate = FeeRule::Rate(RateFee::new(dec!(0.01), dec!(0.01), FeeAsset::Quote).unwrap());
        let i = btcusdt();
        let (q, p) = (Qty::new(dec!(2)), Price::new(dec!(100)));
        let listed = FeeTable::new(flat).with(i.id.clone(), rate);
        // 1% of 2 × 100 = 2.
        assert_eq!(
            listed.fee(&i, Side::Sell, q, p, Liquidity::Taker),
            Fee::Quote(Notional::new(dec!(2)))
        );
        assert_eq!(
            FeeTable::new(flat).fee(&i, Side::Sell, q, p, Liquidity::Taker),
            Fee::Quote(Notional::new(dec!(1)))
        );
    }
}
