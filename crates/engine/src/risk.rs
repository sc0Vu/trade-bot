//! Turns a strategy's [`Signal`](bot_core::Signal) into an [`Order`] a broker will accept.
//!
//! v1 risk is sizing and venue filters only: whitelist membership, quote
//! amount to base units, rounding to lot and tick,
//! `Instrument::check_order`, and the venue's price band around its average
//! price (`Instrument::check_band`) for limit prices. A quote-sized market buy stays a budget: the
//! broker sizes it at the fill price, so it can't overspend when the price
//! moves between decision and fill. The bot's exposure budget
//! ([`check_exposure`], `[limits] max_exposure`) is checked here too, so a
//! backtest refuses exactly what a live run does, as are the correlated
//! groups' budgets ([`check_group_exposure`], `[limits.groups.<name>]`)
//! and the daily loss
//! limit's test ([`daily_loss_reached`], `[engine] daily_loss`). The
//! freefall guard comes later and slots in here.

use bot_core::{
    FilterError, Instrument, Notional, Order, OrderId, OrderKind, OrderSpec, Price, Side, Size,
    Timestamp,
};
use std::fmt;

/// Why a signal didn't become an order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RiskRejection {
    /// The instrument isn't in the resolved whitelist.
    NotInUniverse,
    /// A market order (or a quote-sized one) needs a reference price, and
    /// there is no candle for the instrument yet.
    NoReferencePrice,
    /// The sized, rounded order breaks a venue filter.
    Filter(FilterError),
    Invalid(bot_core::Error),
    /// The order would take the bot's exposure past its budget
    /// ([`check_exposure`]).
    OverExposure,
    /// The order would take a correlated group's exposure past its budget
    /// ([`check_group_exposure`], `[limits.groups.<group>]`).
    OverGroupExposure {
        /// The group's name, as configured.
        group: String,
    },
    /// The day's loss reached `[engine] daily_loss` ([`daily_loss_reached`]):
    /// nothing that opens or adds until the next UTC day.
    DailyLoss,
    /// The instrument's newest bar is older than `[engine]
    /// stale_after_bars` bars ([`is_stale`]): nothing that opens or adds.
    Stale,
}

impl fmt::Display for RiskRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInUniverse => f.write_str("instrument not in universe"),
            Self::NoReferencePrice => f.write_str("no reference price yet"),
            Self::Filter(e) => write!(f, "{e}"),
            Self::Invalid(e) => write!(f, "{e}"),
            Self::OverExposure => f.write_str(
                "order would take the bot's exposure past [limits] max_exposure: \
                 only orders that reduce a position",
            ),
            Self::OverGroupExposure { group } => write!(
                f,
                "order would take group {group:?}'s exposure past [limits.groups.{group}] \
                 max_exposure: only orders that reduce a position"
            ),
            Self::DailyLoss => f.write_str(
                "the day's loss reached [engine] daily_loss: only orders that reduce \
                 a position until the next UTC day",
            ),
            Self::Stale => f.write_str(
                "the instrument's newest bar is older than [engine] stale_after_bars: \
                 only orders that reduce a position",
            ),
        }
    }
}

/// What risk knows of an instrument's market when a signal is decided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MarketPrices {
    /// The last close: a market order's sizing and check price.
    pub last_close: Option<Price>,
    /// The venue's average price for its price band, estimated from
    /// history (`Instrument::average_price`). `None`: unknown, so limit
    /// prices aren't checked against the band.
    pub average: Option<Price>,
}

/// The price an order is sized and checked at: its own limit for resting
/// kinds, else the last close as `Instrument::market_price` rounds it (a
/// market order sends no price; checking an off-tick close raw refused
/// every order on history fetched with today's filters).
fn order_price(
    i: &Instrument,
    side: Side,
    kind: OrderKind,
    reference: Option<Price>,
) -> Result<Option<Price>, FilterError> {
    Ok(match kind {
        OrderKind::Market => reference.map(|p| i.market_price(p, side)).transpose()?,
        OrderKind::Limit { price, .. } => Some(price),
        OrderKind::StopMarket { stop } => Some(stop),
        OrderKind::StopLimit { limit, .. } => Some(limit),
    })
}

/// Rounds an order's prices to tick so rounding never makes it act sooner
/// or more aggressively: limits toward the passive side, stops away from
/// the market (a buy stop up, a sell stop down). A price that can't be
/// rounded inside `Decimal`'s range is [`FilterError::Overflow`].
fn round_kind(i: &Instrument, side: Side, kind: OrderKind) -> Result<OrderKind, FilterError> {
    let away = match side {
        Side::Buy => Side::Sell,
        Side::Sell => Side::Buy,
    };
    Ok(match kind {
        OrderKind::Market => OrderKind::Market,
        OrderKind::Limit { price, tif } => OrderKind::Limit {
            price: i.round_price(price, side)?,
            tif,
        },
        OrderKind::StopMarket { stop } => OrderKind::StopMarket {
            stop: i.round_price(stop, away)?,
        },
        OrderKind::StopLimit { stop, limit, tif } => OrderKind::StopLimit {
            stop: i.round_price(stop, away)?,
            limit: i.round_price(limit, side)?,
            tif,
        },
    })
}

/// Builds the order for one `Submit` signal.
///
/// `market` holds the last close and the band's average price. `now` is
/// the time of the event the signal was decided on, which becomes the
/// order's `created_at` so the broker can't fill it on that same event.
///
/// The band applies to a limit price (limit, stop-limit): Binance refuses
/// one outside it with `-1013 PERCENT_PRICE_BY_SIDE`, even a buy far above
/// the market that would fill at once. Market and stop-market orders send
/// no limit price and aren't checked.
pub fn to_order(
    id: OrderId,
    instrument: Option<&Instrument>,
    side: Side,
    size: Size,
    kind: OrderKind,
    market: MarketPrices,
    now: Timestamp,
) -> Result<Order, RiskRejection> {
    let i = instrument.ok_or(RiskRejection::NotInUniverse)?;
    let kind = round_kind(i, side, kind).map_err(RiskRejection::Filter)?;
    let price = order_price(i, side, kind, market.last_close)
        .map_err(RiskRejection::Filter)?
        .ok_or(RiskRejection::NoReferencePrice)?;
    let raw = match size {
        Size::Base(q) => q,
        Size::Quote(n) => i.qty_for(n, price).map_err(RiskRejection::Filter)?,
    };
    let qty = i.round_qty(raw);
    // For a budget buy this checks the size it would have at the reference
    // price; the broker re-checks at the real fill price.
    i.check_order(qty, price).map_err(RiskRejection::Filter)?;
    if let (Some(avg), OrderKind::Limit { price: limit, .. } | OrderKind::StopLimit { limit, .. }) =
        (market.average, kind)
    {
        i.check_band(limit, side, avg)
            .map_err(RiskRejection::Filter)?;
    }
    let size = match (size, kind, side) {
        (Size::Quote(budget), OrderKind::Market, Side::Buy) => Size::Quote(budget),
        _ => Size::Base(qty),
    };
    Order::new(OrderSpec {
        id,
        instrument: i.id.clone(),
        side,
        size,
        kind,
        created_at: now,
    })
    .map_err(RiskRejection::Invalid)
}

/// The per-bot budget (`[limits] max_exposure`): an order that adds
/// exposure (`exchange::exposure::added`) is refused when `current` (the
/// bot's holdings plus what its working orders could add) plus `adding`
/// would exceed `limit`. Exactly at the limit is allowed: a budget names
/// the most the bot may hold, as a venue's maximum does. An order that
/// adds nothing (a sale, a cover) always passes, even over the budget, so
/// a bot already past it (prices rose) can still get out.
///
/// Refused, not clipped: a clipped order is one the strategy didn't decide
/// (a different size, maybe under the venue's minimum), and the strategy
/// hears a refusal through `on_rejected` as it does a venue's `-2010`.
pub fn check_exposure(
    limit: Notional,
    current: Notional,
    adding: Notional,
) -> Result<(), RiskRejection> {
    if fits(limit, current, adding) {
        return Ok(());
    }
    tracing::debug!(
        limit = %limit.get(),
        current = %current.get(),
        adding = %adding.get(),
        "exposure budget refuses order"
    );
    Err(RiskRejection::OverExposure)
}

/// Whether `current` plus `adding` stays within `limit` (exactly at it
/// fits); an order that adds nothing always fits.
fn fits(limit: Notional, current: Notional, adding: Notional) -> bool {
    !adding.is_positive() || current.get().saturating_add(adding.get()) <= limit.get()
}

/// A budget over instruments that move together (`[limits.groups.<name>]`):
/// several large caps, or BTC beside its ETFs and miners, are one bet as
/// far as a drawdown goes, and the bot-wide `max_exposure` can't tell a
/// spread book from three copies of the same position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExposureGroup {
    /// The group's name (`[a-z0-9_]{1,32}`), shown in the refusal.
    pub name: String,
    /// Its instruments, full ids. An instrument may be in several groups;
    /// every one of them is checked.
    pub instruments: Vec<bot_core::InstrumentId>,
    /// The most the group may hold, in the whitelist's quote.
    pub max_exposure: Notional,
}

impl ExposureGroup {
    /// Whether `id` is one of the group's instruments.
    pub fn contains(&self, id: &bot_core::InstrumentId) -> bool {
        self.instruments.contains(id)
    }
}

/// [`check_exposure`] for one correlated group: `current` = Σ over the
/// group's instruments of what they hold plus what their working orders
/// could add, gross (a long in one and a short in another add up: a pair
/// trade inside the group isn't netted, too strict rather than too loose).
/// Same edge (exactly at the cap allowed) and same exit rule (an order
/// adding nothing always passes).
pub fn check_group_exposure(
    group: &ExposureGroup,
    current: Notional,
    adding: Notional,
) -> Result<(), RiskRejection> {
    if fits(group.max_exposure, current, adding) {
        return Ok(());
    }
    tracing::debug!(
        group = %group.name,
        limit = %group.max_exposure.get(),
        current = %current.get(),
        adding = %adding.get(),
        "group exposure budget refuses order"
    );
    Err(RiskRejection::OverGroupExposure {
        group: group.name.clone(),
    })
}

/// Whether the day's loss reached the limit (`[engine] daily_loss`):
/// `pnl` (the run's P&L now) at or below `baseline` (its P&L when the UTC
/// day began) minus `limit`. Exactly at the limit counts: the limit names
/// the most the bot may lose in a day. Both P&L figures are measured the
/// same way (realized plus open positions at their last close), so the
/// capital they'd be added to cancels out: an amount needs no capital.
pub fn daily_loss_reached(baseline: Notional, pnl: Notional, limit: Notional) -> bool {
    pnl.get() <= baseline.get().saturating_sub(limit.get())
}

/// Whether an instrument's newest bar is too old to open on (`[engine]
/// stale_after_bars`): more than `bars` of its own `interval` lie between
/// that bar's close (`last_close`) and `now`, the time of the event being
/// decided on; no bar at all is stale. Judged by event time, never the
/// wall clock, so a backtest refuses exactly what a live run does. A bar
/// of the same close time not yet delivered (the feed hands instruments
/// over one by one) is one interval old: `bars` ≥ 1 never refuses it.
pub fn is_stale(
    last_close: Option<Timestamp>,
    interval: bot_core::Interval,
    now: Timestamp,
    bars: u32,
) -> bool {
    let Some(close) = last_close else {
        return true;
    };
    let limit = interval.as_millis().saturating_mul(i64::from(bars));
    now.as_millis().saturating_sub(close.as_millis()) > limit
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests_support::btcusdt;
    use bot_core::{Qty, TimeInForce};
    use rust_decimal_macros::dec;

    fn go(size: Size, kind: OrderKind, reference: Option<Price>) -> Result<Order, RiskRejection> {
        to_order(
            OrderId::new("o-1").unwrap(),
            Some(&btcusdt()),
            Side::Buy,
            size,
            kind,
            MarketPrices {
                last_close: reference,
                average: None,
            },
            Timestamp::from_millis(0),
        )
    }

    /// Absurd sizes are refused as filter failures, not panics: 1e27
    /// quote at a 0.01 close is 1e29 units (past Decimal's ~7.9e28), and
    /// 1e27 units at a 1e27 limit is a 1e54 notional. Both panicked before.
    #[test]
    fn absurd_sizes_are_refused_not_panicked_on() {
        let quote = go(
            Size::Quote(Notional::new(dec!(1e27))),
            OrderKind::Limit {
                price: Price::new(dec!(0.01)),
                tif: TimeInForce::Gtc,
            },
            None,
        );
        assert_eq!(quote, Err(RiskRejection::Filter(FilterError::Overflow)));
        let base = go(
            Size::Base(Qty::new(dec!(1e27))),
            OrderKind::Limit {
                price: Price::new(dec!(1e27)),
                tif: TimeInForce::Gtc,
            },
            None,
        );
        assert_eq!(base, Err(RiskRejection::Filter(FilterError::Overflow)));
    }

    #[test]
    fn quote_market_buy_stays_a_budget() {
        let o = go(
            Size::Quote(Notional::new(dec!(1000))),
            OrderKind::Market,
            Some(Price::new(dec!(60000))),
        )
        .unwrap();
        assert_eq!(o.size, Size::Quote(Notional::new(dec!(1000))));
    }

    #[test]
    fn quote_market_sell_converts_at_last_close_and_rounds_down() {
        // 1000 / 60000 = 0.016666.. -> lot 0.00001 -> 0.01666
        let o = to_order(
            OrderId::new("o-1").unwrap(),
            Some(&btcusdt()),
            Side::Sell,
            Size::Quote(Notional::new(dec!(1000))),
            OrderKind::Market,
            MarketPrices {
                last_close: Some(Price::new(dec!(60000))),
                average: None,
            },
            Timestamp::from_millis(0),
        )
        .unwrap();
        assert_eq!(o.size, Size::Base(Qty::new(dec!(0.01666))));
    }

    #[test]
    fn limit_sized_at_its_own_price_and_rounded_passive() {
        let kind = OrderKind::Limit {
            price: Price::new(dec!(99.999)),
            tif: TimeInForce::Gtc,
        };
        let o = go(Size::Quote(Notional::new(dec!(100))), kind, None).unwrap();
        // Buy limit 99.999 rounds down to 99.99; 100 / 99.99 = 1.00010001.. -> 1.00010
        assert_eq!(
            o.kind,
            OrderKind::Limit {
                price: Price::new(dec!(99.99)),
                tif: TimeInForce::Gtc
            }
        );
        assert_eq!(o.size, Size::Base(Qty::new(dec!(1.0001))));
    }

    /// A last close off the tick (history under today's filters) is
    /// rounded against the trader, not refused. 0.0001 BTC at 49999.999:
    /// a buy checks at 50000.00 (notional 5, the minimum: accepted); a
    /// sell at 49999.99 (4.999999 < 5: refused as too small).
    #[test]
    fn market_reference_off_tick_is_rounded_against_the_trader() {
        let at = |side| {
            to_order(
                OrderId::new("o-1").unwrap(),
                Some(&btcusdt()),
                side,
                Size::Base(Qty::new(dec!(0.0001))),
                OrderKind::Market,
                MarketPrices {
                    last_close: Some(Price::new(dec!(49999.999))),
                    average: None,
                },
                Timestamp::from_millis(0),
            )
        };
        assert!(at(Side::Buy).is_ok());
        assert_eq!(
            at(Side::Sell).unwrap_err(),
            RiskRejection::Filter(FilterError::BelowMinNotional)
        );
    }

    fn banded() -> Instrument {
        Instrument::new(bot_core::InstrumentSpec {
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
        .unwrap()
    }

    /// Average 80 000: a buy may be priced 40 000..=96 000, a sell
    /// 64 000..=160 000 (BTCUSDT's band). Checked on the rounded limit.
    #[test]
    fn limit_outside_the_price_band_is_refused() {
        let i = banded();
        let avg = Some(Price::new(dec!(80000)));
        let order = |side, kind, avg| {
            to_order(
                OrderId::new("o-1").unwrap(),
                Some(&i),
                side,
                Size::Base(Qty::new(dec!(0.001))),
                kind,
                MarketPrices {
                    last_close: Some(Price::new(dec!(80000))),
                    average: avg,
                },
                Timestamp::from_millis(0),
            )
        };
        let limit = |p| OrderKind::Limit {
            price: Price::new(p),
            tif: TimeInForce::Gtc,
        };
        let band = Err(RiskRejection::Filter(FilterError::OutsidePriceBand));
        assert!(order(Side::Buy, limit(dec!(96000)), avg).is_ok());
        assert_eq!(
            order(Side::Buy, limit(dec!(96000.01)), avg).map(|_| ()),
            band
        );
        // 96000.009 rounds down to 96000.00: inside.
        assert!(order(Side::Buy, limit(dec!(96000.009)), avg).is_ok());
        assert_eq!(
            order(Side::Buy, limit(dec!(39999.99)), avg).map(|_| ()),
            band
        );
        assert_eq!(
            order(Side::Sell, limit(dec!(63999.99)), avg).map(|_| ()),
            band
        );
        assert!(order(Side::Sell, limit(dec!(160000)), avg).is_ok());
        let stop_limit = OrderKind::StopLimit {
            stop: Price::new(dec!(97000)),
            limit: Price::new(dec!(97000)),
            tif: TimeInForce::Gtc,
        };
        assert_eq!(order(Side::Buy, stop_limit, avg).map(|_| ()), band);
        // No limit price, or no average known: nothing to check.
        assert!(order(Side::Buy, OrderKind::Market, avg).is_ok());
        assert!(order(Side::Buy, limit(dec!(200000)), None).is_ok());
    }

    #[test]
    fn rejections() {
        let q = Size::Base(Qty::new(dec!(1)));
        assert_eq!(
            go(q, OrderKind::Market, None).unwrap_err(),
            RiskRejection::NoReferencePrice
        );
        // 4 USDT < 5 min notional.
        assert_eq!(
            go(
                Size::Quote(Notional::new(dec!(4))),
                OrderKind::Market,
                Some(Price::new(dec!(100)))
            )
            .unwrap_err(),
            RiskRejection::Filter(FilterError::BelowMinNotional)
        );
        let none = to_order(
            OrderId::new("o-1").unwrap(),
            None,
            Side::Buy,
            q,
            OrderKind::Market,
            MarketPrices {
                last_close: Some(Price::new(dec!(100))),
                average: None,
            },
            Timestamp::from_millis(0),
        );
        assert_eq!(none.unwrap_err(), RiskRejection::NotInUniverse);
    }

    /// Budget 1 000 with 600 held: 400 more is exactly the budget
    /// (allowed), 400.01 is past it; a sale (adds 0) passes even when the
    /// bot is already over (1 200 held).
    #[test]
    fn the_budget_allows_its_edge_and_never_blocks_an_exit() {
        let n = |d| Notional::new(d);
        assert_eq!(
            check_exposure(n(dec!(1000)), n(dec!(600)), n(dec!(400))),
            Ok(())
        );
        assert_eq!(
            check_exposure(n(dec!(1000)), n(dec!(600)), n(dec!(400.01))),
            Err(RiskRejection::OverExposure)
        );
        assert_eq!(
            check_exposure(n(dec!(1000)), n(dec!(1200)), Notional::ZERO),
            Ok(())
        );
    }

    /// Group "majors" capped at 1 000 with 700 held across it: 300 more
    /// is exactly the cap (allowed), 300.01 past it (refused, naming the
    /// group); a sale (adds 0) passes over the cap.
    #[test]
    fn a_group_budget_allows_its_edge_and_names_itself() {
        let n = |d| Notional::new(d);
        let g = ExposureGroup {
            name: "majors".into(),
            instruments: vec!["binance:BTCUSDT".parse().unwrap()],
            max_exposure: n(dec!(1000)),
        };
        assert!(g.contains(&"binance:BTCUSDT".parse().unwrap()));
        assert!(!g.contains(&"binance:ETHUSDT".parse().unwrap()));
        assert_eq!(check_group_exposure(&g, n(dec!(700)), n(dec!(300))), Ok(()));
        let refused = check_group_exposure(&g, n(dec!(700)), n(dec!(300.01))).unwrap_err();
        assert_eq!(
            refused,
            RiskRejection::OverGroupExposure {
                group: "majors".into()
            }
        );
        assert!(refused.to_string().contains("\"majors\""), "{refused}");
        assert_eq!(
            check_group_exposure(&g, n(dec!(1500)), Notional::ZERO),
            Ok(())
        );
    }

    /// Limit 100 from a day that began at P&L +20: −79.99 is 99.99 down
    /// (not yet), −80 exactly 100 down (reached), −80.01 past it. From a
    /// day that began at −50: −150 reached, −149.99 not.
    #[test]
    fn the_daily_loss_counts_from_the_days_start_and_includes_its_edge() {
        let n = |d| Notional::new(d);
        let limit = n(dec!(100));
        assert!(!daily_loss_reached(n(dec!(20)), n(dec!(-79.99)), limit));
        assert!(daily_loss_reached(n(dec!(20)), n(dec!(-80)), limit));
        assert!(daily_loss_reached(n(dec!(20)), n(dec!(-80.01)), limit));
        assert!(daily_loss_reached(n(dec!(-50)), n(dec!(-150)), limit));
        assert!(!daily_loss_reached(n(dec!(-50)), n(dec!(-149.99)), limit));
    }

    /// 1h bars, limit 2: a bar closed at 01:59:59.999 is fresh at
    /// 03:59:59.999 (exactly 2 h) and stale 1 ms later; none is stale.
    #[test]
    fn a_bar_is_stale_past_its_limit_in_event_time() {
        let t = Timestamp::from_millis;
        let hour = 3_600_000;
        let close = Some(t(2 * hour - 1));
        let h1 = bot_core::Interval::H1;
        assert!(!is_stale(close, h1, t(2 * hour - 1), 2));
        assert!(!is_stale(close, h1, t(4 * hour - 1), 2));
        assert!(is_stale(close, h1, t(4 * hour), 2));
        assert!(is_stale(None, h1, t(0), 2));
    }
}
