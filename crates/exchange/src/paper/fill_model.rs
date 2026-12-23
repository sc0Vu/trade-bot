use bot_core::{
    Candle, Decimal, Liquidity, Order, OrderKind, Price, Side, Size, TimeInForce, Timestamp,
};

/// Where a simulated order executes, before slippage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Execution {
    pub price: Price,
    pub liquidity: Liquidity,
    /// Executed at the candle's open (stamped `open_time`) rather than
    /// somewhere inside it (stamped `close_time`, the first moment the
    /// fill is known).
    pub at_open: bool,
}

impl Execution {
    /// When it executed in `candle`: its open, or its close for a fill
    /// somewhere inside it (the first moment it is known).
    pub fn time(&self, candle: &Candle) -> Timestamp {
        if self.at_open {
            candle.open_time
        } else {
            candle.close_time
        }
    }
}

/// Broker-tracked state of a pending order that the model may need.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OrderState {
    /// A stop-limit whose stop has traded; it now behaves as a limit.
    pub triggered: bool,
    /// This is the first candle the order is evaluated on in its current
    /// form (since submission, or since its stop triggered). Immediate-only
    /// orders (IOC/FOK) can only fill now.
    pub first_look: bool,
    /// A limit the venue ran as a market order: sent at or through the
    /// last close to a venue that converts such limits (eToro: a buy
    /// limit ≥ last close, a sell ≤ it, go out as market orders;
    /// [`FillModel::marketable_is_market`]). Fills at the next open.
    pub marketable: bool,
}

impl OrderState {
    /// A new order's state: first look, not triggered; `marketable` as
    /// [`FillModel::marketable_is_market`] and the last close decide.
    pub fn new(model: &dyn FillModel, order: &Order, last_close: Option<Price>) -> Self {
        let marketable = model.marketable_is_market()
            && match (order.kind, last_close) {
                (OrderKind::Limit { price, .. }, Some(close)) => match order.side {
                    Side::Buy => price >= close,
                    Side::Sell => price <= close,
                },
                _ => false,
            };
        Self {
            triggered: false,
            first_look: true,
            marketable,
        }
    }
}

/// What happens to a pending order on one candle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Fill(Execution),
    /// Stop-limit triggered; evaluate as a limit from the next candle.
    Trigger,
    /// Keep waiting.
    Rest,
    /// Remove unfilled (IOC/FOK that couldn't fill immediately).
    Expire,
}

/// Decides whether and where a pending order fills against a candle.
///
/// Called only with candles that opened after the order was created, so the
/// model never sees the bar the order was decided on. A candle is four
/// prices with no path between them, so every model is an assumption; the
/// broker makes it swappable and the engine and strategies never see it.
pub trait FillModel: Send + Sync {
    fn evaluate(&self, order: &Order, state: OrderState, candle: &Candle) -> Decision;

    /// Refuses at submit an order the venue being modelled doesn't take
    /// (the broker reports it like the venue's refusal). Default: all.
    fn accepts(&self, _order: &Order) -> Result<(), &'static str> {
        Ok(())
    }

    /// Whether a limit fill's slippage stops at the limit price (a real
    /// limit never fills worse). False for a model whose "limit" becomes a
    /// market order once touched. Default true.
    fn caps_at_limit(&self) -> bool {
        true
    }

    /// Whether the venue sends a limit at or through the last close as a
    /// market order (eToro, `EtoroBroker`): brokers then mark it
    /// [`OrderState::marketable`] at submit. Default false.
    fn marketable_is_market(&self) -> bool {
        false
    }
}

/// eToro's order model ([`crate::etoro`]): its resting "limit" is
/// market-if-touched — once the price touches the limit the order executes
/// at market, so it can fill worse than the limit (no cap; slippage
/// applies), and a touch is enough (no queue to wait in).
///
/// - Market: the next open, taker (as [`NextOpenFillModel`]).
/// - Limit buy (GTC): on its first candle an open at or below the limit
///   fills at the open; afterwards (or within that candle) `low <= limit`
///   fills at the limit; taker either way. Sell mirrors (`open >=`,
///   `high >=`; live it is a take-profit on the position).
/// - Refused at submit (as live): IOC/FOK limits (eToro's `limitIOC`
///   ignored its limit on the demo account, 2026-11-18) and stops.
#[derive(Clone, Copy, Debug, Default)]
pub struct TouchFillModel;

impl FillModel for TouchFillModel {
    fn evaluate(&self, order: &Order, state: OrderState, c: &Candle) -> Decision {
        match order.kind {
            OrderKind::Market => Decision::Fill(Execution {
                price: c.open,
                liquidity: Liquidity::Taker,
                at_open: true,
            }),
            // Live sent it as a market order: the next open, whatever it is.
            OrderKind::Limit { .. } if state.marketable => Decision::Fill(Execution {
                price: c.open,
                liquidity: Liquidity::Taker,
                at_open: true,
            }),
            OrderKind::Limit { price, .. } => {
                let (at_open, touched) = match order.side {
                    Side::Buy => (c.open <= price, c.low <= price),
                    Side::Sell => (c.open >= price, c.high >= price),
                };
                if state.first_look && at_open {
                    Decision::Fill(Execution {
                        price: c.open,
                        liquidity: Liquidity::Taker,
                        at_open: true,
                    })
                } else if touched {
                    Decision::Fill(Execution {
                        price,
                        liquidity: Liquidity::Taker,
                        at_open: false,
                    })
                } else {
                    Decision::Rest
                }
            }
            // Refused at submit; never pending.
            OrderKind::StopMarket { .. } | OrderKind::StopLimit { .. } => Decision::Expire,
        }
    }

    fn marketable_is_market(&self) -> bool {
        true
    }

    fn accepts(&self, order: &Order) -> Result<(), &'static str> {
        match order.kind {
            OrderKind::Market => Ok(()),
            OrderKind::Limit {
                tif: TimeInForce::Gtc,
                ..
            } => Ok(()),
            OrderKind::Limit { .. } => Err("eToro takes no immediate-or-cancel limit order"),
            OrderKind::StopMarket { .. } | OrderKind::StopLimit { .. } => {
                Err("eToro stop orders aren't supported")
            }
        }
    }

    fn caps_at_limit(&self) -> bool {
        false
    }
}

/// Default fill model: the rules in CLAUDE.md "Backtest fill model".
///
/// - Market: fills at the candle's open, taker.
/// - Limit buy: on its first candle, if the open is strictly below the
///   limit the order was marketable and fills at the open, taker. Otherwise
///   it rests and fills at the limit, maker, only when price trades
///   through it (`low < limit`). Price merely touching the limit
///   (`low == limit`) is no fill: queue position is unknown, and an order
///   at the last trade price usually just joins the book. Sell mirrors with
///   `open > limit` and `high > limit`. IOC/FOK fill only at the open of
///   their first candle, else expire; GTC rests.
/// - Stop-market buy: fills at the open if the open is at or above the stop
///   (gapped through), else at the stop if `high >= stop`, taker. Sell
///   mirrors with `low`.
/// - Stop-limit: triggers like a stop, then becomes a limit evaluated from
///   the next candle. Never fills on the trigger candle: whether price came
///   back to the limit after touching the stop is unknowable from OHLC, so
///   the model assumes the worse case (no fill yet).
///
/// No partial fills: an order fills entirely or not at all.
#[derive(Clone, Copy, Debug, Default)]
pub struct NextOpenFillModel;

impl NextOpenFillModel {
    fn limit(side: Side, limit: Price, tif: TimeInForce, first_look: bool, c: &Candle) -> Decision {
        // Strict: an order at exactly the open price would rest, not cross.
        let marketable_at_open = match side {
            Side::Buy => c.open < limit,
            Side::Sell => c.open > limit,
        };
        if first_look && marketable_at_open {
            return Decision::Fill(Execution {
                price: c.open,
                liquidity: Liquidity::Taker,
                at_open: true,
            });
        }
        if tif != TimeInForce::Gtc {
            return Decision::Expire;
        }
        // A resting order fills at its own price only if the market traded
        // through it, crossing at the open (later candles) or inside the bar.
        let traded_through = match side {
            Side::Buy => c.low < limit,
            Side::Sell => c.high > limit,
        };
        if traded_through {
            Decision::Fill(Execution {
                price: limit,
                liquidity: Liquidity::Maker,
                at_open: false,
            })
        } else {
            Decision::Rest
        }
    }

    /// Where a stop triggers on `c`, if it does: the open when gapped
    /// through, else the stop itself.
    fn stop_hit(side: Side, stop: Price, c: &Candle) -> Option<(Price, bool)> {
        match side {
            Side::Buy if c.open >= stop => Some((c.open, true)),
            Side::Buy if c.high >= stop => Some((stop, false)),
            Side::Sell if c.open <= stop => Some((c.open, true)),
            Side::Sell if c.low <= stop => Some((stop, false)),
            _ => None,
        }
    }
}

impl FillModel for NextOpenFillModel {
    fn evaluate(&self, order: &Order, state: OrderState, c: &Candle) -> Decision {
        match order.kind {
            OrderKind::Market => Decision::Fill(Execution {
                price: c.open,
                liquidity: Liquidity::Taker,
                at_open: true,
            }),
            OrderKind::Limit { price, tif } => {
                Self::limit(order.side, price, tif, state.first_look, c)
            }
            OrderKind::StopMarket { stop } => match Self::stop_hit(order.side, stop, c) {
                Some((price, at_open)) => Decision::Fill(Execution {
                    price,
                    liquidity: Liquidity::Taker,
                    at_open,
                }),
                None => Decision::Rest,
            },
            OrderKind::StopLimit { stop, limit, tif } => {
                if state.triggered {
                    Self::limit(order.side, limit, tif, state.first_look, c)
                } else if Self::stop_hit(order.side, stop, c).is_some() {
                    Decision::Trigger
                } else {
                    Decision::Rest
                }
            }
        }
    }
}

/// Caps a fill at a share of its bar's volume, all or nothing: wraps
/// another model and lets an order fill only on a bar where it is at most
/// `max_share` of what traded (base units for a base-sized order, quote
/// volume for a quote budget). Otherwise:
///
/// - a market or resting limit order waits for a bar with enough volume
///   (and fills there as the inner model says: a market order at that
///   bar's open);
/// - a stop-market that triggers on a thin bar is triggered all the same
///   and fills, as a market order, at the open of the first bar with
///   enough volume;
/// - an immediate-only order (IOC/FOK) expires unfilled.
///
/// No partial fills (as every model here): too big a share is a delay,
/// never a smaller fill. On a thin market a real order walks the book
/// instead and fills at once at a worse price; this model has no impact
/// cost, so it can't say which is cheaper (unmeasured). It shows what a
/// low-volume whitelist hides: orders that couldn't have filled at the
/// bar the default model assumes. Needs real volume (not eToro's bars:
/// often none).
#[derive(Debug)]
pub struct VolumeFillModel<M> {
    inner: M,
    max_share: Decimal,
}

impl<M: FillModel> VolumeFillModel<M> {
    /// `max_share` in (0, 1].
    pub fn new(inner: M, max_share: Decimal) -> Result<Self, &'static str> {
        if max_share <= Decimal::ZERO || max_share > Decimal::ONE {
            return Err("the volume share must be in (0, 1]");
        }
        Ok(Self { inner, max_share })
    }

    fn fits(&self, order: &Order, c: &Candle) -> bool {
        match order.size {
            Size::Base(q) => q.get() <= self.max_share * c.volume.get(),
            Size::Quote(n) => n.get() <= self.max_share * c.quote_volume.get(),
        }
    }
}

impl<M: FillModel> FillModel for VolumeFillModel<M> {
    fn evaluate(&self, order: &Order, state: OrderState, c: &Candle) -> Decision {
        let fits = self.fits(order, c);
        if let OrderKind::StopMarket { .. } = order.kind
            && state.triggered
        {
            // Triggered on a bar too thin to fill: now a market order.
            return if fits {
                Decision::Fill(Execution {
                    price: c.open,
                    liquidity: Liquidity::Taker,
                    at_open: true,
                })
            } else {
                Decision::Rest
            };
        }
        match self.inner.evaluate(order, state, c) {
            Decision::Fill(e) if fits => Decision::Fill(e),
            Decision::Fill(_) => match order.kind {
                OrderKind::StopMarket { .. } => Decision::Trigger,
                OrderKind::Limit { tif, .. } | OrderKind::StopLimit { tif, .. }
                    if tif != TimeInForce::Gtc =>
                {
                    Decision::Expire
                }
                _ => Decision::Rest,
            },
            other => other,
        }
    }

    fn accepts(&self, order: &Order) -> Result<(), &'static str> {
        self.inner.accepts(order)
    }

    fn caps_at_limit(&self) -> bool {
        self.inner.caps_at_limit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::test_support::{btcusdt, candle};
    use bot_core::{OrderId, OrderSpec, Qty, Size, Timestamp};
    use rust_decimal_macros::dec;

    fn order(side: Side, kind: OrderKind) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new("o-1").unwrap(),
            instrument: btcusdt().id.clone(),
            side,
            size: Size::Base(Qty::new(dec!(1))),
            kind,
            created_at: Timestamp::from_millis(0),
        })
        .unwrap()
    }

    fn p(s: &str) -> Price {
        s.parse().unwrap()
    }

    fn eval(side: Side, kind: OrderKind, state: OrderState, ohlc: [&str; 4]) -> Decision {
        NextOpenFillModel.evaluate(&order(side, kind), state, &candle(1, ohlc))
    }

    const FIRST: OrderState = OrderState {
        triggered: false,
        first_look: true,
        marketable: false,
    };
    const LATER: OrderState = OrderState {
        triggered: false,
        first_look: false,
        marketable: false,
    };

    fn fill(price: &str, liquidity: Liquidity, at_open: bool) -> Decision {
        Decision::Fill(Execution {
            price: p(price),
            liquidity,
            at_open,
        })
    }

    const BAR: [&str; 4] = ["100", "105", "95", "102"];

    #[test]
    fn market_fills_at_open_as_taker() {
        assert_eq!(
            eval(Side::Buy, OrderKind::Market, FIRST, BAR),
            fill("100", Liquidity::Taker, true)
        );
        assert_eq!(
            eval(Side::Sell, OrderKind::Market, FIRST, BAR),
            fill("100", Liquidity::Taker, true)
        );
    }

    #[test]
    fn limit_buy() {
        let lim = |price: &str, tif| OrderKind::Limit {
            price: p(price),
            tif,
        };
        // Marketable at the open: fills at the (better) open, taker.
        assert_eq!(
            eval(Side::Buy, lim("101", TimeInForce::Gtc), FIRST, BAR),
            fill("100", Liquidity::Taker, true)
        );
        // Touched inside the bar: fills at the limit, maker.
        assert_eq!(
            eval(Side::Buy, lim("97", TimeInForce::Gtc), FIRST, BAR),
            fill("97", Liquidity::Maker, false)
        );
        // Never reached.
        assert_eq!(
            eval(Side::Buy, lim("90", TimeInForce::Gtc), FIRST, BAR),
            Decision::Rest
        );
        // Resting from an earlier bar: below-limit open still fills at limit.
        assert_eq!(
            eval(Side::Buy, lim("101", TimeInForce::Gtc), LATER, BAR),
            fill("101", Liquidity::Maker, false)
        );
        // Limit equal to the open isn't marketable; it rests and fills at
        // the limit, maker, because the low (95) trades through it.
        assert_eq!(
            eval(Side::Buy, lim("100", TimeInForce::Gtc), FIRST, BAR),
            fill("100", Liquidity::Maker, false)
        );
        // Low exactly at the limit: touched, not traded through. No fill.
        assert_eq!(
            eval(Side::Buy, lim("95", TimeInForce::Gtc), FIRST, BAR),
            Decision::Rest
        );
    }

    #[test]
    fn limit_sell() {
        let lim = |price: &str| OrderKind::Limit {
            price: p(price),
            tif: TimeInForce::Gtc,
        };
        assert_eq!(
            eval(Side::Sell, lim("99"), FIRST, BAR),
            fill("100", Liquidity::Taker, true)
        );
        assert_eq!(
            eval(Side::Sell, lim("104"), FIRST, BAR),
            fill("104", Liquidity::Maker, false)
        );
        assert_eq!(eval(Side::Sell, lim("106"), FIRST, BAR), Decision::Rest);
        // Equal to the open: rests, then the high (105) trades through it.
        assert_eq!(
            eval(Side::Sell, lim("100"), FIRST, BAR),
            fill("100", Liquidity::Maker, false)
        );
        // High exactly at the limit: no fill.
        assert_eq!(eval(Side::Sell, lim("105"), FIRST, BAR), Decision::Rest);
    }

    #[test]
    fn immediate_limits_only_fill_at_first_open() {
        for tif in [TimeInForce::Ioc, TimeInForce::Fok] {
            let at_open = OrderKind::Limit {
                price: p("101"),
                tif,
            };
            assert_eq!(
                eval(Side::Buy, at_open, FIRST, BAR),
                fill("100", Liquidity::Taker, true)
            );
            // Would touch inside the bar, but that isn't immediate.
            let inside = OrderKind::Limit {
                price: p("97"),
                tif,
            };
            assert_eq!(eval(Side::Buy, inside, FIRST, BAR), Decision::Expire);
            // At exactly the open: not marketable, so an immediate order expires.
            let at_par = OrderKind::Limit {
                price: p("100"),
                tif,
            };
            assert_eq!(eval(Side::Buy, at_par, FIRST, BAR), Decision::Expire);
        }
    }

    #[test]
    fn stop_market() {
        let stop = |s: &str| OrderKind::StopMarket { stop: p(s) };
        // Buy stop inside the bar: fills at the stop.
        assert_eq!(
            eval(Side::Buy, stop("103"), FIRST, BAR),
            fill("103", Liquidity::Taker, false)
        );
        // Gapped through: fills at the worse open.
        assert_eq!(
            eval(Side::Buy, stop("99"), FIRST, BAR),
            fill("100", Liquidity::Taker, true)
        );
        assert_eq!(eval(Side::Buy, stop("106"), FIRST, BAR), Decision::Rest);
        // Sell stop mirrors on the low.
        assert_eq!(
            eval(Side::Sell, stop("96"), FIRST, BAR),
            fill("96", Liquidity::Taker, false)
        );
        assert_eq!(
            eval(Side::Sell, stop("101"), FIRST, BAR),
            fill("100", Liquidity::Taker, true)
        );
        assert_eq!(eval(Side::Sell, stop("94"), FIRST, BAR), Decision::Rest);
    }

    #[test]
    fn stop_limit_triggers_then_fills_as_limit_next_bar() {
        let kind = OrderKind::StopLimit {
            stop: p("103"),
            limit: p("104"),
            tif: TimeInForce::Gtc,
        };
        assert_eq!(eval(Side::Buy, kind, FIRST, BAR), Decision::Trigger);
        let triggered = OrderState {
            triggered: true,
            first_look: true,
            marketable: false,
        };
        assert_eq!(
            eval(
                Side::Buy,
                kind,
                triggered,
                ["103.50", "104", "103", "103.80"]
            ),
            fill("103.50", Liquidity::Taker, true)
        );
        assert_eq!(
            eval(Side::Buy, kind, FIRST, ["100", "102", "99", "101"]),
            Decision::Rest
        );
    }

    mod touch {
        use super::*;

        fn limit(side: Side, price: &str) -> Order {
            order(
                side,
                OrderKind::Limit {
                    price: price.parse().unwrap(),
                    tif: TimeInForce::Gtc,
                },
            )
        }

        fn first() -> OrderState {
            OrderState {
                triggered: false,
                first_look: true,
                marketable: false,
            }
        }

        fn later() -> OrderState {
            OrderState {
                triggered: false,
                first_look: false,
                marketable: false,
            }
        }

        /// Buy limit 100: open 99 (at or below) → the open; open 101, low
        /// exactly 100 → a touch fills at 100 (NextOpen would wait for a
        /// trade-through); low 100.01 → rests. Sell mirrors.
        #[test]
        fn a_touch_fills_at_the_limit_as_a_taker() {
            let m = TouchFillModel;
            let fill = |p: &str, at_open| {
                Decision::Fill(Execution {
                    price: p.parse().unwrap(),
                    liquidity: Liquidity::Taker,
                    at_open,
                })
            };
            assert_eq!(
                m.evaluate(
                    &limit(Side::Buy, "100"),
                    first(),
                    &candle(1, ["99", "102", "98", "101"])
                ),
                fill("99", true)
            );
            assert_eq!(
                m.evaluate(
                    &limit(Side::Buy, "100"),
                    later(),
                    &candle(1, ["101", "102", "100", "101"])
                ),
                fill("100", false)
            );
            assert_eq!(
                m.evaluate(
                    &limit(Side::Buy, "100"),
                    later(),
                    &candle(1, ["101", "102", "100.01", "101"])
                ),
                Decision::Rest
            );
            assert_eq!(
                m.evaluate(
                    &limit(Side::Sell, "100"),
                    later(),
                    &candle(1, ["99", "100", "98", "99"])
                ),
                fill("100", false)
            );
            assert_eq!(
                m.evaluate(
                    &limit(Side::Sell, "100"),
                    first(),
                    &candle(1, ["100", "101", "99", "99"])
                ),
                fill("100", true)
            );
            assert!(!m.caps_at_limit());
        }

        #[test]
        fn ioc_limits_and_stops_are_refused() {
            let m = TouchFillModel;
            let ioc = order(
                Side::Buy,
                OrderKind::Limit {
                    price: "100".parse().unwrap(),
                    tif: TimeInForce::Ioc,
                },
            );
            assert!(m.accepts(&ioc).is_err());
            assert!(
                m.accepts(&order(
                    Side::Sell,
                    OrderKind::StopMarket {
                        stop: "90".parse().unwrap()
                    }
                ))
                .is_err()
            );
            assert!(m.accepts(&limit(Side::Buy, "100")).is_ok());
            assert!(m.accepts(&order(Side::Buy, OrderKind::Market)).is_ok());
        }
    }

    /// `candle(1, ohlc)` with `volume` base units and `quote` quote volume.
    fn thin(ohlc: [&str; 4], volume: &str, quote: &str) -> Candle {
        Candle::new(bot_core::CandleSpec {
            volume: bot_core::Qty::new(volume.parse().unwrap()),
            quote_volume: bot_core::Notional::new(quote.parse().unwrap()),
            ..candle(1, ohlc).into()
        })
        .unwrap()
    }

    /// Half the bar's volume at most. Market 1 BTC: a bar of 1 traded →
    /// waits; 2 traded → fills at the open (exactly half fits). A quote
    /// budget of 50 is held against quote volume: 99 waits, 100 fills.
    #[test]
    fn volume_caps_market_orders_by_waiting() {
        let m = VolumeFillModel::new(NextOpenFillModel, dec!(0.5)).unwrap();
        let o = order(Side::Buy, OrderKind::Market);
        let bar = ["100", "105", "95", "101"];
        assert_eq!(
            m.evaluate(&o, FIRST, &thin(bar, "1", "1000")),
            Decision::Rest
        );
        assert_eq!(
            m.evaluate(&o, LATER, &thin(bar, "2", "1000")),
            fill("100", Liquidity::Taker, true)
        );
        let q = Order::new(OrderSpec {
            size: Size::Quote(bot_core::Notional::new(dec!(50))),
            ..o.clone().into()
        })
        .unwrap();
        assert_eq!(
            m.evaluate(&q, FIRST, &thin(bar, "1000", "99")),
            Decision::Rest
        );
        assert_eq!(
            m.evaluate(&q, FIRST, &thin(bar, "1000", "100")),
            fill("100", Liquidity::Taker, true)
        );
    }

    /// A sell stop at 90 hit on a thin bar (low 85, 1 traded) triggers;
    /// triggered, it waits on another thin bar even though the price is
    /// back above the stop, then fills at the open (97) of a bar with
    /// enough volume, as a market order would.
    #[test]
    fn a_stop_hit_on_a_thin_bar_stays_triggered() {
        let m = VolumeFillModel::new(NextOpenFillModel, dec!(0.5)).unwrap();
        let o = order(Side::Sell, OrderKind::StopMarket { stop: p("90") });
        assert_eq!(
            m.evaluate(&o, FIRST, &thin(["95", "96", "85", "88"], "1", "90")),
            Decision::Trigger
        );
        let triggered = OrderState {
            triggered: true,
            first_look: true,
            marketable: false,
        };
        let above = ["97", "99", "96", "98"];
        assert_eq!(
            m.evaluate(&o, triggered, &thin(above, "1", "97")),
            Decision::Rest
        );
        assert_eq!(
            m.evaluate(&o, triggered, &thin(above, "2", "194")),
            fill("97", Liquidity::Taker, true)
        );
    }

    /// A marketable IOC buy (limit 110, open 100) on a thin bar expires;
    /// a GTC limit traded through (low 95 < 98) on a thin bar keeps
    /// resting; what the inner model rests stays resting; the share must
    /// be in (0, 1].
    #[test]
    fn volume_caps_limits_and_checks_its_share() {
        let m = VolumeFillModel::new(NextOpenFillModel, dec!(0.5)).unwrap();
        let bar = ["100", "105", "95", "101"];
        let ioc = order(
            Side::Buy,
            OrderKind::Limit {
                price: p("110"),
                tif: TimeInForce::Ioc,
            },
        );
        assert_eq!(
            m.evaluate(&ioc, FIRST, &thin(bar, "1", "100")),
            Decision::Expire
        );
        let gtc = order(
            Side::Buy,
            OrderKind::Limit {
                price: p("98"),
                tif: TimeInForce::Gtc,
            },
        );
        assert_eq!(
            m.evaluate(&gtc, LATER, &thin(bar, "1", "100")),
            Decision::Rest
        );
        assert_eq!(
            m.evaluate(&gtc, LATER, &thin(bar, "10", "1000")),
            fill("98", Liquidity::Maker, false)
        );
        let low = order(
            Side::Buy,
            OrderKind::Limit {
                price: p("90"),
                tif: TimeInForce::Gtc,
            },
        );
        assert_eq!(
            m.evaluate(&low, LATER, &thin(bar, "10", "1000")),
            Decision::Rest
        );
        assert!(VolumeFillModel::new(NextOpenFillModel, dec!(0)).is_err());
        assert!(VolumeFillModel::new(NextOpenFillModel, dec!(1.01)).is_err());
        assert!(VolumeFillModel::new(NextOpenFillModel, dec!(1)).is_ok());
    }
}
