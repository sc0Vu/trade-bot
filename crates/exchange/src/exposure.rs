//! How much a position or an order puts at stake, in the quote asset: the
//! measure behind the exposure limits (`[limits] max_exposure` in
//! `engine::risk`, `[limits] account_max` in the live brokers through
//! [`crate::account_cap`]).
//!
//! Exposure = |[`Instrument::notional`]|(qty, last close): a spot holding
//! by its value, a perpetual or CFD by its notional whichever the side (a
//! 1 BTC short at 50 000 is 50 000 at stake, the same as a long). The last
//! close, not the order's own price, values an order too: what it would
//! hold once filled, valued as the holdings are. A quote-budget market buy
//! counts its budget (what it may spend), since its size is only known at
//! the fill.

use bot_core::{Instrument, Notional, Order, OrderKind, Position, Price, Qty, Side, Size};
use rust_decimal::Decimal;

/// Why an order couldn't be valued: no last close, and a market order
/// carries no price of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoPrice;

/// |notional| of `p` at `close`; without a close yet (a restart before the
/// first candle), |cost basis|: what was paid for it.
pub fn held(i: &Instrument, p: &Position, close: Option<Price>) -> Notional {
    match close {
        Some(px) => i
            .checked_notional(p.qty(), px)
            .map(Notional::abs)
            // Past Decimal's range: as much as can be at stake.
            .unwrap_or(Notional::new(Decimal::MAX)),
        None => p.cost_basis().abs(),
    }
}

/// Whether `order` could open or grow a position that is `held` units
/// now (signed): a buy unless short, a sell when flat or short on an
/// instrument that can be shorted. Reduce-only orders never do.
pub fn opens(i: &Instrument, held: Qty, order: &Order) -> bool {
    if order.reduce_only() {
        return false;
    }
    match order.side {
        Side::Buy => !held.is_negative(),
        Side::Sell => !held.is_positive() && i.allows_short(),
    }
}

/// What `order` would add to the exposure of a position of `held` units if
/// it filled whole: max(0, |held ± qty| − |held|) at `close` (else the
/// order's own limit or stop price). A quote-budget market buy on a
/// position that isn't short adds its budget. Zero for an order that only
/// reduces (a spot sell, a buy covering a short, anything reduce-only).
pub fn added(
    i: &Instrument,
    held: Qty,
    order: &Order,
    close: Option<Price>,
) -> Result<Notional, NoPrice> {
    if order.reduce_only() || (order.side == Side::Sell && !i.allows_short()) {
        return Ok(Notional::ZERO);
    }
    if let (Size::Quote(budget), Side::Buy, false) = (order.size, order.side, held.is_negative()) {
        return Ok(budget.abs());
    }
    let own = match order.kind {
        OrderKind::Market => None,
        OrderKind::Limit { price, .. } | OrderKind::StopLimit { limit: price, .. } => Some(price),
        OrderKind::StopMarket { stop } => Some(stop),
    };
    let px = close.or(own).ok_or(NoPrice)?;
    let qty = match order.size {
        Size::Base(q) => q.get(),
        Size::Quote(n) => i.qty_for(n, px).map_err(|_| NoPrice)?.get(),
    };
    let signed = match order.side {
        Side::Buy => qty,
        Side::Sell => -qty,
    };
    let before = held.get().abs();
    let after = (held.get() + signed).abs();
    let grown = (after - before).max(Decimal::ZERO);
    Ok(i.checked_notional(Qty::new(grown), px)
        .map(Notional::abs)
        .unwrap_or(Notional::new(Decimal::MAX)))
}

/// Saturating sum of exposures: an absurd one never panics, it fills the
/// budget.
pub fn sum(parts: impl IntoIterator<Item = Notional>) -> Notional {
    Notional::new(
        parts
            .into_iter()
            .fold(Decimal::ZERO, |acc, n| acc.saturating_add(n.get())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{Asset, AssetClass, InstrumentSpec, OrderId, OrderSpec, TimeInForce, Timestamp};
    use rust_decimal_macros::dec;

    fn inst(class: AssetClass) -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "binance:BTCUSDT".parse().unwrap(),
            class,
            base: Asset::new("BTC").unwrap(),
            quote: Asset::new("USDT").unwrap(),
            tick_size: Price::new(dec!(0.01)),
            lot_size: Qty::new(dec!(0.001)),
            min_qty: Qty::new(dec!(0.001)),
            min_notional: Notional::new(dec!(5)),
            max_open_orders: None,
            max_open_stops: None,
            price_band: None,
        })
        .unwrap()
    }

    fn order(side: Side, size: Size, kind: OrderKind) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new("o-1").unwrap(),
            instrument: "binance:BTCUSDT".parse().unwrap(),
            side,
            size,
            kind,
            created_at: Timestamp::from_millis(0),
        })
        .unwrap()
    }

    fn px(p: Decimal) -> Option<Price> {
        Some(Price::new(p))
    }

    #[test]
    fn a_spot_buy_adds_its_value_at_the_last_close() {
        let i = inst(AssetClass::Spot);
        // 0.2 BTC at close 50 000 = 10 000, whatever the limit (45 000).
        let o = order(
            Side::Buy,
            Size::Base(Qty::new(dec!(0.2))),
            OrderKind::Limit {
                price: Price::new(dec!(45000)),
                tif: TimeInForce::Gtc,
            },
        );
        assert_eq!(
            added(&i, Qty::new(dec!(1)), &o, px(dec!(50000))),
            Ok(Notional::new(dec!(10000)))
        );
        // No close yet: its own limit, 0.2 · 45 000 = 9 000.
        assert_eq!(
            added(&i, Qty::ZERO, &o, None),
            Ok(Notional::new(dec!(9000)))
        );
        // A market order without a close can't be valued.
        let m = order(
            Side::Buy,
            Size::Base(Qty::new(dec!(0.2))),
            OrderKind::Market,
        );
        assert_eq!(added(&i, Qty::ZERO, &m, None), Err(NoPrice));
    }

    #[test]
    fn a_quote_budget_buy_counts_its_budget() {
        let i = inst(AssetClass::Spot);
        let o = order(
            Side::Buy,
            Size::Quote(Notional::new(dec!(750))),
            OrderKind::Market,
        );
        assert_eq!(
            added(&i, Qty::ZERO, &o, px(dec!(50000))),
            Ok(Notional::new(dec!(750)))
        );
        assert_eq!(added(&i, Qty::ZERO, &o, None), Ok(Notional::new(dec!(750))));
    }

    #[test]
    fn spot_sells_and_reduce_only_orders_add_nothing() {
        let i = inst(AssetClass::Spot);
        let sell = order(Side::Sell, Size::Base(Qty::new(dec!(1))), OrderKind::Market);
        assert_eq!(
            added(&i, Qty::new(dec!(1)), &sell, px(dec!(50000))),
            Ok(Notional::ZERO)
        );
        assert!(!opens(&i, Qty::ZERO, &sell));
        let p = inst(AssetClass::Perpetual);
        let reduce = order(Side::Buy, Size::Base(Qty::new(dec!(1))), OrderKind::Market)
            .with_reduce_only()
            .unwrap();
        assert_eq!(
            added(&p, Qty::new(dec!(-1)), &reduce, px(dec!(50000))),
            Ok(Notional::ZERO)
        );
    }

    /// Perps count by |notional|: a short adds like a long; a buy of 3
    /// against a 1 short leaves 2 long, |2| − |−1| = 1 more unit at stake
    /// (50 000); a buy of 1 against it only reduces (0).
    #[test]
    fn a_perp_short_counts_by_its_notional() {
        let i = inst(AssetClass::Perpetual);
        let short = order(
            Side::Sell,
            Size::Base(Qty::new(dec!(0.5))),
            OrderKind::Market,
        );
        assert!(opens(&i, Qty::ZERO, &short));
        assert_eq!(
            added(&i, Qty::ZERO, &short, px(dec!(40000))),
            Ok(Notional::new(dec!(20000)))
        );
        let flip = order(Side::Buy, Size::Base(Qty::new(dec!(3))), OrderKind::Market);
        assert_eq!(
            added(&i, Qty::new(dec!(-1)), &flip, px(dec!(50000))),
            Ok(Notional::new(dec!(50000)))
        );
        let cover = order(Side::Buy, Size::Base(Qty::new(dec!(1))), OrderKind::Market);
        assert_eq!(
            added(&i, Qty::new(dec!(-1)), &cover, px(dec!(50000))),
            Ok(Notional::ZERO)
        );
        let p = Position::from_parts(
            "binance:BTCUSDT".parse().unwrap(),
            Qty::new(dec!(-2)),
            Notional::new(dec!(-90000)),
            Notional::ZERO,
        )
        .unwrap();
        // −2 at close 50 000: 100 000 at stake; no close: |basis| 90 000.
        assert_eq!(held(&i, &p, px(dec!(50000))), Notional::new(dec!(100000)));
        assert_eq!(held(&i, &p, None), Notional::new(dec!(90000)));
    }
}
