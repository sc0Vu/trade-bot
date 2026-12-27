//! The per-account cap (`[limits] account_max`): the most a venue account
//! may hold, whoever placed the trades (other bots on the same key, the
//! app, a person). Live order routes only: a paper or backtest run has no
//! account, so its only limit is the bot's own budget (`engine::risk`).
//!
//! A broker holding an [`AccountCap`] checks it at submit, before any
//! order that could open or grow a position ([`exposure::opens`]): the
//! account's holdings (from the venue's own account read) + what the
//! bot's working orders could add + what this order adds, valued like the
//! bot's budget ([`exposure`]: at the last close), must stay ≤ the cap.
//! Over it → [`ExchangeError::Rejected`], an order rejection the strategy
//! hears (`on_rejected`) and the run goes on.
//!
//! **Freshness.** The account is read again before an opening order when
//! the last read is older than [`ACCOUNT_CAP_MAX_AGE`] (5 s); Binance
//! spot's idle account check (the same `/api/v3/account` read) refreshes
//! it for free. 5 s because the read is
//! cheap next to an order (Binance `/api/v3/account` weight 20 of 4 800 a
//! minute: at most 12 reads a minute = 5%; OKX balance 10 per 2 s; eToro
//! portfolio 60 a minute) and staleness is what lets two bots overshoot:
//! several orders of one event share one read, the bot's own just-sent
//! orders being counted as working.
//!
//! **Fail closed.** A read that fails refuses the opening order (warned
//! once per streak, [`FailureStreak`]); a stale read is never used.
//! Sales and reductions never read and are never refused.
//!
//! **Unpriced holdings.** A holding the bot can't value (no whitelisted
//! pair of that coin in the cap's quote: BNB kept for fees, an airdrop,
//! another bot's coin) counts 0, with one warning per asset per run.
//! Refusing instead would stop every opening order for good over dust no
//! config can price; the cap is on what the account holds in coins this
//! bot can price. A coin of the whitelist not yet priced (no candle seen)
//! refuses: it will be priced at the next candle.
//!
//! **Concurrency.** Two bots on one account read, then submit, apart: each
//! can pass a check the other's order is about to fail, so together they
//! can overshoot the cap by at most one order each (more bots, one order
//! each). The cap is a guard rail, not a lock.

use crate::ExchangeError;
use crate::exposure;
use crate::streak::FailureStreak;
use bot_core::{Asset, Instrument, InstrumentId, MarketEvent, Notional, Order, Price, Timestamp};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// How old an account read may be when an opening order is checked
/// against it (module docs).
pub const ACCOUNT_CAP_MAX_AGE: Duration = Duration::from_secs(5);

/// The order-rejection reason when the cap refuses.
pub const OVER_CAP: &str = "order would take the account's holdings past [limits] account_max: \
     only orders that reduce a position";
/// The reason when the account can't be read (fail closed).
pub const READ_FAILED: &str =
    "account read failed: opening orders refused while [limits] account_max can't be checked";
/// The reason when a whitelisted holding or the order has no price yet.
pub const NO_PRICE: &str = "no price yet to check [limits] account_max against";

/// One holding of an account read, as the broker found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Held {
    /// `qty` (signed for a perp short) of a whitelisted instrument, valued
    /// at its last close.
    Priced {
        instrument: InstrumentId,
        qty: Decimal,
    },
    /// Already valued by the venue in the cap's quote (a futures position
    /// on a symbol outside the whitelist: Binance's `notional`).
    Valued(Notional),
    /// Something the bot can't value (name for the warning): counted 0.
    Unpriced(String),
}

/// The cap and what it knows: last closes seen, the last account value
/// read, and when.
#[derive(Debug)]
pub struct AccountCap {
    max: Notional,
    /// The whitelist's one quote asset: the cap's unit, and the cash a
    /// spot account read skips.
    quote: Asset,
    max_age: Duration,
    /// Account value at the last successful read, and when.
    read: Option<(Instant, Notional)>,
    closes: HashMap<InstrumentId, (Timestamp, Price)>,
    streak: FailureStreak,
    warned: HashSet<String>,
}

impl AccountCap {
    /// A cap of `max` in the quote shared by every one of `instruments`
    /// (the run's whitelist), reads trusted for [`ACCOUNT_CAP_MAX_AGE`].
    /// A whitelist with two quotes is refused: holdings in two units
    /// can't be summed against one cap.
    pub fn new(max: Notional, instruments: &[Instrument]) -> Result<Self, ExchangeError> {
        let mut quotes = instruments.iter().map(|i| &i.quote);
        let Some(quote) = quotes.next().cloned() else {
            return Err(ExchangeError::Config(
                "[limits] account_max needs at least one instrument".into(),
            ));
        };
        if quotes.any(|q| *q != quote) {
            return Err(ExchangeError::Config(
                "[limits] account_max needs one quote asset across the whitelist".into(),
            ));
        }
        Ok(Self {
            max,
            quote,
            max_age: ACCOUNT_CAP_MAX_AGE,
            read: None,
            closes: HashMap::new(),
            streak: FailureStreak::default(),
            warned: HashSet::new(),
        })
    }

    /// The cap's quote asset.
    pub fn quote(&self) -> &Asset {
        &self.quote
    }

    /// Spot balances (asset → units, free + locked) as [`Held`]: the
    /// quote itself is cash (skipped), zero balances skipped, a coin with
    /// a whitelisted `<coin><quote>` pair priced by it, anything else
    /// unpriced.
    pub fn spot_holdings<'a>(
        &self,
        balances: impl IntoIterator<Item = (&'a str, Decimal)>,
        instruments: &HashMap<InstrumentId, Instrument>,
    ) -> Vec<Held> {
        let quote = self.quote.as_str();
        let mut out = Vec::new();
        for (asset, qty) in balances {
            if qty.is_zero() || asset == quote {
                continue;
            }
            // Two pairs of one coin in one quote on one venue don't
            // exist; pick deterministically anyway.
            let pair = instruments
                .values()
                .filter(|i| i.base.as_str() == asset && i.quote.as_str() == quote)
                .min_by_key(|i| i.id.to_string());
            out.push(match pair {
                Some(i) => Held::Priced {
                    instrument: i.id.clone(),
                    qty,
                },
                None => Held::Unpriced(asset.to_owned()),
            });
        }
        out
    }

    /// Trusts a read for `age` instead (tests: zero = read every time).
    pub fn with_max_age(mut self, age: Duration) -> Self {
        self.max_age = age;
        self
    }

    /// Notes the close of every candle (live or backfilled) the broker
    /// settles on: holdings are valued at the newest.
    pub fn observe(&mut self, event: &MarketEvent) {
        if let MarketEvent::Candle(c) | MarketEvent::Backfill(c) = event {
            let newer = self
                .closes
                .get(&c.instrument)
                .is_none_or(|(t, _)| *t <= c.close_time);
            if newer {
                self.closes
                    .insert(c.instrument.clone(), (c.close_time, c.close));
            }
        }
    }

    /// The newest close seen for `id`.
    pub fn close(&self, id: &InstrumentId) -> Option<Price> {
        self.closes.get(id).map(|(_, p)| *p)
    }

    /// Whether an opening order needs a fresh read first.
    pub fn due(&self) -> bool {
        self.read.is_none_or(|(at, _)| at.elapsed() > self.max_age)
    }

    /// Takes the outcome of an account read: values the holdings and keeps
    /// the total, or (a failed read) forgets the last one and refuses,
    /// warning once per streak. A whitelisted holding without a close yet
    /// refuses too.
    pub fn record(
        &mut self,
        read: Result<Vec<Held>, ExchangeError>,
        instruments: &HashMap<InstrumentId, Instrument>,
    ) -> Result<(), ExchangeError> {
        let held = match read {
            Ok(h) => h,
            Err(e) => {
                self.read = None;
                if self.streak.fail() {
                    tracing::warn!(error = %e, "account read for account_max failed: opening orders refused until it works");
                } else {
                    tracing::debug!(error = %e, "account read for account_max failed again");
                }
                return Err(ExchangeError::Rejected(READ_FAILED));
            }
        };
        if let Some(n) = self.streak.ok() {
            tracing::info!(failures = n, "account read for account_max works again");
        }
        let mut parts = Vec::with_capacity(held.len());
        for h in held {
            match h {
                Held::Priced { instrument, qty } => {
                    let (Some(i), Some(close)) =
                        (instruments.get(&instrument), self.close(&instrument))
                    else {
                        self.read = None;
                        return Err(ExchangeError::Rejected(NO_PRICE));
                    };
                    parts.push(
                        i.checked_notional(bot_core::Qty::new(qty), close)
                            .map(Notional::abs)
                            .unwrap_or(Notional::new(Decimal::MAX)),
                    );
                }
                Held::Valued(n) => parts.push(n.abs()),
                Held::Unpriced(name) => {
                    if self.warned.insert(name.clone()) {
                        tracing::warn!(asset = %name, "account holds something the bot can't price: counted 0 against account_max");
                    }
                }
            }
        }
        self.read = Some((Instant::now(), exposure::sum(parts)));
        Ok(())
    }

    /// Checks one opening `order` (on `instrument`, our position `held`
    /// units) against the last read: account value + what `working` (our
    /// orders still able to fill, each with its instrument and our
    /// position there) could add + what `order` adds ≤ the cap. Exactly
    /// at the cap is allowed (as the bot's budget). Call [`Self::record`]
    /// first when [`Self::due`].
    pub fn check<'a>(
        &self,
        instrument: &Instrument,
        held: bot_core::Qty,
        order: &Order,
        working: impl IntoIterator<Item = (&'a Instrument, bot_core::Qty, &'a Order)>,
    ) -> Result<(), ExchangeError> {
        let Some((_, account)) = self.read else {
            return Err(ExchangeError::Rejected(READ_FAILED));
        };
        let adding = exposure::added(instrument, held, order, self.close(&instrument.id))
            .map_err(|_| ExchangeError::Rejected(NO_PRICE))?;
        if !adding.is_positive() {
            return Ok(());
        }
        let ours = exposure::sum(working.into_iter().map(|(i, q, o)| {
            exposure::added(i, q, o, self.close(&i.id)).unwrap_or(Notional::new(Decimal::MAX))
        }));
        let total = exposure::sum([account, ours, adding]);
        if total > self.max {
            tracing::debug!(
                cap = %self.max.get(),
                account = %account.get(),
                working = %ours.get(),
                adding = %adding.get(),
                "account_max refuses order"
            );
            return Err(ExchangeError::Rejected(OVER_CAP));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bot_core::{
        AssetClass, Candle, CandleSpec, InstrumentSpec, Interval, OrderId, OrderKind, OrderSpec,
        Qty, Side, Size,
    };
    use rust_decimal_macros::dec;

    /// The reason of an order rejection, `None` for anything else.
    pub(crate) fn refused<T>(r: Result<T, ExchangeError>) -> Option<&'static str> {
        match r {
            Err(ExchangeError::Rejected(why)) => Some(why),
            _ => None,
        }
    }

    pub(crate) fn spot(sym: &str, base: &str) -> Instrument {
        Instrument::new(InstrumentSpec {
            id: format!("binance:{sym}").parse().unwrap(),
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

    pub(crate) fn candle(i: &Instrument, close: Decimal) -> MarketEvent {
        let c = Price::new(close);
        MarketEvent::Candle(
            Candle::new(CandleSpec {
                instrument: i.id.clone(),
                interval: Interval::M1,
                open_time: Timestamp::from_millis(0),
                close_time: Timestamp::from_millis(59_999),
                open: c,
                high: c,
                low: c,
                close: c,
                volume: Qty::new(dec!(1)),
                quote_volume: Notional::new(close),
            })
            .unwrap(),
        )
    }

    fn buy(i: &Instrument, quote: Decimal) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new("o-1").unwrap(),
            instrument: i.id.clone(),
            side: Side::Buy,
            size: Size::Quote(Notional::new(quote)),
            kind: OrderKind::Market,
            created_at: Timestamp::from_millis(0),
        })
        .unwrap()
    }

    fn map(is: &[&Instrument]) -> HashMap<InstrumentId, Instrument> {
        is.iter().map(|i| (i.id.clone(), (*i).clone())).collect()
    }

    /// Account: 0.1 BTC (close 50 000 = 5 000), 2 ETH (close 3 000 = 6 000),
    /// 100 BNB (no pair: 0), 4 000 USDT (cash). Total 11 000. Cap 12 000:
    /// a 1 000 buy reaches it exactly (allowed); 1 000.01 is past it.
    #[test]
    fn values_the_account_and_allows_the_cap_exactly() {
        let btc = spot("BTCUSDT", "BTC");
        let eth = spot("ETHUSDT", "ETH");
        let all = map(&[&btc, &eth]);
        let mut cap =
            AccountCap::new(Notional::new(dec!(12000)), &[btc.clone(), eth.clone()]).unwrap();
        cap.observe(&candle(&btc, dec!(50000)));
        cap.observe(&candle(&eth, dec!(3000)));
        let held = cap.spot_holdings(
            [
                ("BTC", dec!(0.1)),
                ("ETH", dec!(2)),
                ("BNB", dec!(100)),
                ("USDT", dec!(4000)),
                ("XRP", dec!(0)),
            ],
            &all,
        );
        assert!(held.contains(&Held::Unpriced("BNB".into())));
        assert_eq!(held.len(), 3);
        cap.record(Ok(held), &all).unwrap();
        assert!(!cap.due());
        assert!(
            cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000)), [])
                .is_ok()
        );
        assert_eq!(
            refused(cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000.01)), [])),
            Some(OVER_CAP)
        );
        // A working 500 buy of ours counts: 11 000 + 500 + 1 000 > 12 000.
        let working = buy(&eth, dec!(500));
        assert_eq!(
            refused(cap.check(
                &btc,
                Qty::ZERO,
                &buy(&btc, dec!(1000)),
                [(&eth, Qty::ZERO, &working)]
            )),
            Some(OVER_CAP)
        );
    }

    #[test]
    fn a_failed_read_refuses_and_forgets_the_last() {
        let btc = spot("BTCUSDT", "BTC");
        let all = map(&[&btc]);
        let mut cap =
            AccountCap::new(Notional::new(dec!(1000000)), std::slice::from_ref(&btc)).unwrap();
        cap.observe(&candle(&btc, dec!(50000)));
        cap.record(Ok(vec![]), &all).unwrap();
        assert_eq!(
            refused(cap.record(Err(ExchangeError::Http("down".into())), &all)),
            Some(READ_FAILED)
        );
        assert!(cap.due());
        assert_eq!(
            refused(cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(10)), [])),
            Some(READ_FAILED)
        );
    }

    #[test]
    fn a_whitelisted_holding_without_a_close_refuses() {
        let btc = spot("BTCUSDT", "BTC");
        let all = map(&[&btc]);
        let mut cap =
            AccountCap::new(Notional::new(dec!(1000000)), std::slice::from_ref(&btc)).unwrap();
        let held = vec![Held::Priced {
            instrument: btc.id.clone(),
            qty: dec!(1),
        }];
        assert_eq!(refused(cap.record(Ok(held), &all)), Some(NO_PRICE));
    }

    #[test]
    fn two_quotes_are_refused() {
        let btc = spot("BTCUSDT", "BTC");
        let mut fd = spot("BTCFDUSD", "BTC");
        fd = Instrument::new(bot_core::InstrumentSpec {
            quote: Asset::new("FDUSD").unwrap(),
            ..(*fd).clone()
        })
        .unwrap();
        assert!(AccountCap::new(Notional::new(dec!(1)), &[btc, fd]).is_err());
    }
}
