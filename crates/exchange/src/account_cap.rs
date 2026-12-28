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
//! portfolio 60 a minute) and a stale read misses what filled since:
//! several orders of one event share one read, the bot's own just-sent
//! orders being counted as working (and as reservations once ended).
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
//! **Reservations.** Each opening order that passes leaves a
//! [`Reservation`] of what it could add, kept while it works and, once it
//! ends, until an account read starts [`SETTLE_MARGIN`](crate::account_share::SETTLE_MARGIN) after the end
//! (a read begun earlier may predate its fill:
//! [`crate::account_share`], What counts). The bot's own working orders
//! are valued afresh from the broker's list, so its own reservations
//! count only once ended: that also closes the window where an order
//! filled after the last read and left the working list before the next.
//!
//! **Concurrency.** Bots on one machine and one account (same key,
//! network and venue: [`AccountMax::share_dir`]) share their reservations
//! through [`AccountShare`]: the check reads the others' reservations and
//! writes its own under one file lock, so the sum of every bot's orders
//! stays ≤ the cap. Bots on different machines are not coordinated: each
//! can overshoot it by one order (more machines, one order each).

use crate::ExchangeError;
use crate::account_share::{AccountShare, Clock, Reservation};
use crate::exposure;
use crate::streak::FailureStreak;
use bot_core::{
    Asset, Instrument, InstrumentId, MarketEvent, Notional, Order, OrderId, Price, Timestamp,
};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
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
/// The reason when the reservations shared with the account's other bots
/// can't be read or written (fail closed).
pub const SHARE_FAILED: &str = "account reservations shared with other bots unreadable: \
     opening orders refused while [limits] account_max can't be checked";

/// `[limits] account_max` as a run configures it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountMax {
    /// The cap, in the whitelist's quote.
    pub max: Notional,
    /// The folder of reservations shared by every bot on this machine
    /// trading the same account ([`AccountShare`]); `None` = this bot's
    /// own reservations only.
    pub share_dir: Option<PathBuf>,
}

impl AccountMax {
    /// A cap with no shared folder.
    pub fn alone(max: Notional) -> Self {
        Self {
            max,
            share_dir: None,
        }
    }
}

/// When an account read was sent (ms since the epoch, [`Clock`]), from
/// [`AccountCap::begin_read`]: an ended reservation counts against reads
/// sent before its order's end + [`SETTLE_MARGIN`](crate::account_share::SETTLE_MARGIN).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadStart(i64);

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
    /// Account value at the last successful read, when it completed (for
    /// freshness) and when it was sent (for reservations).
    read: Option<(Instant, ReadStart, Notional)>,
    closes: HashMap<InstrumentId, (Timestamp, Price)>,
    streak: FailureStreak,
    warned: HashSet<String>,
    clock: Clock,
    /// This bot's reservations: working, and ended ones not yet pruned.
    own: Vec<Reservation>,
    /// Shared with the account's other bots on this machine.
    share: Option<AccountShare>,
    /// Failures writing ours to the share outside a check (warned once).
    publish_streak: FailureStreak,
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
            clock: Clock::system(),
            own: Vec::new(),
            share: None,
            publish_streak: FailureStreak::default(),
        })
    }

    /// The cap `cfg` describes over `instruments` (as [`Self::new`]),
    /// joined to its shared folder when it names one. The folder can't be
    /// opened → a config error (the run doesn't start).
    pub fn configured(cfg: &AccountMax, instruments: &[Instrument]) -> Result<Self, ExchangeError> {
        let cap = Self::new(cfg.max, instruments)?;
        match &cfg.share_dir {
            None => Ok(cap),
            Some(dir) => {
                let share = AccountShare::open(dir, cap.quote.as_str(), cap.clock.clone())
                    .map_err(|e| {
                        ExchangeError::Config(format!(
                            "[limits] account_max: reservations folder {}: {e}",
                            dir.display()
                        ))
                    })?;
                Ok(cap.with_share(share))
            }
        }
    }

    /// Shares reservations with the account's other bots through `share`.
    pub fn with_share(mut self, share: AccountShare) -> Self {
        self.share = Some(share);
        self
    }

    /// Reads time from `clock` instead of the system's (tests). Set before
    /// [`Self::with_share`]'s share is opened, with the same clock.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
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
        self.read
            .is_none_or(|(at, _, _)| at.elapsed() > self.max_age)
    }

    /// Now, to be passed to [`Self::record`]: call just before sending the
    /// account read.
    pub fn begin_read(&self) -> ReadStart {
        ReadStart(self.clock.now())
    }

    /// Takes the outcome of an account read sent at `started`: values the
    /// holdings and keeps the total, or (a failed read) forgets the last
    /// one and refuses, warning once per streak. A whitelisted holding
    /// without a close yet refuses too.
    pub fn record(
        &mut self,
        started: ReadStart,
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
        self.read = Some((Instant::now(), started, exposure::sum(parts)));
        Ok(())
    }

    /// Marks ended every reservation of ours whose order is not among
    /// `working` (the broker's orders that can still fill, cancelling ones
    /// included) and drops expired ones; returns whether anything changed.
    fn end_missing<'a>(&mut self, working: impl IntoIterator<Item = &'a OrderId>) -> bool {
        let working: HashSet<&str> = working.into_iter().map(OrderId::as_str).collect();
        let now = self.clock.now();
        let mut changed = false;
        for r in &mut self.own {
            if r.ended_at.is_none() && !working.contains(r.order.as_str()) {
                r.ended_at = Some(now);
                changed = true;
            }
        }
        let before = self.own.len();
        self.own.retain(|r| !r.expired(now));
        changed || self.own.len() != before
    }

    /// Brings the reservations up to date with the broker's working
    /// orders (call at the end of each settle): ended orders' reservations
    /// start ageing out, and the account's other bots see it at once
    /// rather than at our next order. A failed write is a warning (once
    /// per streak): the others then count our ended orders a while longer,
    /// stricter, never looser.
    pub fn sync<'a>(&mut self, working: impl IntoIterator<Item = &'a OrderId>) {
        if !self.end_missing(working) {
            return;
        }
        let Some(share) = self.share.as_ref() else {
            return;
        };
        match share.guard().and_then(|g| share.publish(&g, &self.own)) {
            Ok(()) => {
                if let Some(n) = self.publish_streak.ok() {
                    tracing::info!(failures = n, "account reservations written again");
                }
            }
            Err(e) => {
                if self.publish_streak.fail() {
                    tracing::warn!(error = %e, "account reservations not written: other bots count our ended orders longer");
                } else {
                    tracing::debug!(error = %e, "account reservations not written again");
                }
            }
        }
    }

    /// Checks one opening `order` (on `instrument`, our position `held`
    /// units) against the last read and, when it passes, reserves what it
    /// adds. Account value + what `working` (our orders still able to
    /// fill, each with its instrument and our position there) could add +
    /// our ended reservations that still count + the account's other bots'
    /// reservations that count + what `order` adds ≤ the cap. Exactly at
    /// the cap is allowed (as the bot's budget). Call [`Self::record`]
    /// first when [`Self::due`]. The others' reservations are read and
    /// ours written under the shared folder's lock: no other bot on this
    /// machine decides between the two.
    pub fn check<'a>(
        &mut self,
        instrument: &Instrument,
        held: bot_core::Qty,
        order: &Order,
        working: impl IntoIterator<Item = (&'a Instrument, bot_core::Qty, &'a Order)>,
    ) -> Result<(), ExchangeError> {
        let Some((_, started, account)) = self.read else {
            return Err(ExchangeError::Rejected(READ_FAILED));
        };
        let adding = exposure::added(instrument, held, order, self.close(&instrument.id))
            .map_err(|_| ExchangeError::Rejected(NO_PRICE))?;
        if !adding.is_positive() {
            return Ok(());
        }
        let working: Vec<_> = working.into_iter().collect();
        let ours = exposure::sum(working.iter().map(|(i, q, o)| {
            exposure::added(i, *q, o, self.close(&i.id)).unwrap_or(Notional::new(Decimal::MAX))
        }));
        self.end_missing(working.iter().map(|(_, _, o)| &o.id));
        let ended = exposure::sum(
            self.own
                .iter()
                .filter(|r| r.ended_at.is_some() && r.counts(started.0))
                .map(|r| r.amount),
        );
        let guard = match self.share.as_ref().map(AccountShare::guard).transpose() {
            Ok(g) => g,
            Err(e) => return Err(self.share_failed(&e)),
        };
        let others = match (self.share.as_ref(), guard.as_ref()) {
            (Some(share), Some(g)) => match share.others(g, started.0) {
                Ok(n) => n,
                Err(e) => return Err(self.share_failed(&e)),
            },
            _ => Notional::ZERO,
        };
        let total = exposure::sum([account, ours, ended, others, adding]);
        if total > self.max {
            tracing::debug!(
                cap = %self.max.get(),
                account = %account.get(),
                working = %ours.get(),
                ended = %ended.get(),
                others = %others.get(),
                adding = %adding.get(),
                "account_max refuses order"
            );
            return Err(ExchangeError::Rejected(OVER_CAP));
        }
        self.own.retain(|r| r.order != order.id.as_str());
        self.own.push(Reservation {
            order: order.id.as_str().to_owned(),
            amount: adding,
            created_at: self.clock.now(),
            ended_at: None,
        });
        if let (Some(share), Some(g)) = (self.share.as_ref(), guard.as_ref())
            && let Err(e) = share.publish(g, &self.own)
        {
            self.own.pop();
            return Err(self.share_failed(&e));
        }
        Ok(())
    }

    /// Warns (once per streak, shared with read failures) and refuses.
    fn share_failed(&mut self, e: &std::io::Error) -> ExchangeError {
        if self.streak.fail() {
            tracing::warn!(error = %e, "account reservations unreadable: opening orders refused until they work");
        } else {
            tracing::debug!(error = %e, "account reservations unreadable again");
        }
        ExchangeError::Rejected(SHARE_FAILED)
    }
}

impl Drop for AccountCap {
    /// The run ends: every reservation of ours marked ended now, so the
    /// other bots count them only until their next read (the close-out
    /// cancelled what still worked, and the account holds what filled).
    fn drop(&mut self) {
        if self.share.is_none() {
            return;
        }
        let now = self.clock.now();
        for r in &mut self.own {
            r.ended_at.get_or_insert(now);
        }
        if let Some(share) = self.share.as_ref()
            && let Err(e) = share.guard().and_then(|g| share.publish(&g, &self.own))
        {
            tracing::warn!(error = %e, "account reservations not closed at exit: other bots drop them once they see the run gone");
        }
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
        buy_as("o-1", i, quote)
    }

    fn buy_as(id: &str, i: &Instrument, quote: Decimal) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new(id).unwrap(),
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

    /// A settable clock (ms) and the [`Clock`] reading it.
    fn clock(at: i64) -> (std::sync::Arc<std::sync::atomic::AtomicI64>, Clock) {
        let t = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(at));
        let read = t.clone();
        (
            t,
            Clock::from_fn(move || read.load(std::sync::atomic::Ordering::SeqCst)),
        )
    }

    fn set(t: &std::sync::atomic::AtomicI64, at: i64) {
        t.store(at, std::sync::atomic::Ordering::SeqCst);
    }

    /// An account read now holding `value` USDT worth of BTC (close
    /// 50 000: value / 50 000 BTC).
    fn read_btc(cap: &mut AccountCap, btc: &Instrument, value: Decimal) {
        let started = cap.begin_read();
        let held = vec![Held::Priced {
            instrument: btc.id.clone(),
            qty: value / dec!(50000),
        }];
        cap.record(started, Ok(held), &map(&[btc])).unwrap();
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
        cap.record(cap.begin_read(), Ok(held), &all).unwrap();
        assert!(!cap.due());
        assert_eq!(
            refused(cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000.01)), [])),
            Some(OVER_CAP)
        );
        let first = buy(&btc, dec!(1000));
        assert!(cap.check(&btc, Qty::ZERO, &first, []).is_ok());
        // That 1 000 buy now works: 11 000 + 1 000 + 0.01 > 12 000.
        assert_eq!(
            refused(cap.check(
                &eth,
                Qty::ZERO,
                &buy_as("o-2", &eth, dec!(0.01)),
                [(&btc, Qty::ZERO, &first)]
            )),
            Some(OVER_CAP)
        );
    }

    /// Our own order fills after the last read and leaves the working list
    /// before the next: its reservation still counts against that read
    /// (sent at 1 000, before the end at 5 000), and against a read sent
    /// up to 2 s after the end (7 000), not one sent at 7 001.
    /// Cap 12 000, account 11 000.
    #[test]
    fn an_ended_order_counts_until_a_read_sent_after_it() {
        let btc = spot("BTCUSDT", "BTC");
        let (t, c) = clock(1_000);
        let mut cap = AccountCap::new(Notional::new(dec!(12000)), std::slice::from_ref(&btc))
            .unwrap()
            .with_clock(c);
        cap.observe(&candle(&btc, dec!(50000)));
        read_btc(&mut cap, &btc, dec!(11000));
        assert!(
            cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000)), [])
                .is_ok()
        );
        set(&t, 5_000);
        cap.sync([]);
        // Stale read (11 000, no fill in it) + ended 1 000 + 500 = 12 500.
        assert_eq!(
            refused(cap.check(&btc, Qty::ZERO, &buy_as("o-2", &btc, dec!(500)), [])),
            Some(OVER_CAP)
        );
        // A read sent at 7 000 may still predate the fill: 11 500 + 1 000 + 500.
        set(&t, 7_000);
        read_btc(&mut cap, &btc, dec!(11500));
        assert_eq!(
            refused(cap.check(&btc, Qty::ZERO, &buy_as("o-2", &btc, dec!(500)), [])),
            Some(OVER_CAP)
        );
        // Sent at 7 001: holds the fill; 11 500 + 500 = 12 000, allowed.
        set(&t, 7_001);
        read_btc(&mut cap, &btc, dec!(11500));
        assert!(
            cap.check(&btc, Qty::ZERO, &buy_as("o-2", &btc, dec!(500)), [])
                .is_ok()
        );
    }

    /// Bot `cap` on a folder shared through `dir`, at `c`'s time.
    fn shared(btc: &Instrument, dir: &std::path::Path, c: &Clock) -> AccountCap {
        let mut cap = AccountCap::new(Notional::new(dec!(12000)), std::slice::from_ref(btc))
            .unwrap()
            .with_clock(c.clone())
            .with_share(AccountShare::open(dir, "USDT", c.clone()).unwrap());
        cap.observe(&candle(btc, dec!(50000)));
        cap
    }

    /// Two bots, one account (10 000 held), cap 12 000. A reserves 1 500;
    /// B's 1 000 is refused (10 000 + 1 500 + 1 000 = 12 500), its 500
    /// fits exactly (12 000). A's order is cancelled at 2 000: B still
    /// counts it against its read of 1 000, and against none sent after
    /// 4 000 (end + 2 s): then B's 1 500 fits beside its own working 500.
    #[test]
    fn two_bots_on_one_account_stay_under_the_cap_together() {
        let btc = spot("BTCUSDT", "BTC");
        let dir = crate::account_share::tests::temp_dir("two-bots");
        let (t, c) = clock(1_000);
        let mut a = shared(&btc, &dir, &c);
        let mut b = shared(&btc, &dir, &c);
        read_btc(&mut a, &btc, dec!(10000));
        read_btc(&mut b, &btc, dec!(10000));
        let a1 = buy(&btc, dec!(1500));
        assert!(a.check(&btc, Qty::ZERO, &a1, []).is_ok());
        assert_eq!(
            refused(b.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000)), [])),
            Some(OVER_CAP)
        );
        let b2 = buy_as("o-2", &btc, dec!(500));
        assert!(b.check(&btc, Qty::ZERO, &b2, []).is_ok());
        // A, its 1 500 still working, can't add even 0.01 (12 000 reached).
        assert_eq!(
            refused(a.check(
                &btc,
                Qty::ZERO,
                &buy_as("o-2", &btc, dec!(0.01)),
                [(&btc, Qty::ZERO, &a1)]
            )),
            Some(OVER_CAP)
        );
        set(&t, 2_000);
        a.sync([]);
        let b3 = buy_as("o-3", &btc, dec!(1500));
        assert_eq!(
            refused(b.check(&btc, Qty::ZERO, &b3, [(&btc, Qty::ZERO, &b2)])),
            Some(OVER_CAP)
        );
        set(&t, 4_001);
        read_btc(&mut b, &btc, dec!(10000));
        assert!(
            b.check(&btc, Qty::ZERO, &b3, [(&btc, Qty::ZERO, &b2)])
                .is_ok()
        );
        // B's own two now fill the cap: 10 000 + 500 + 1 500 = 12 000.
        assert_eq!(
            refused(b.check(
                &btc,
                Qty::ZERO,
                &buy_as("o-4", &btc, dec!(0.01)),
                [(&btc, Qty::ZERO, &b2), (&btc, Qty::ZERO, &b3)]
            )),
            Some(OVER_CAP)
        );
        // A's exit marks what it still had working as ended, at 4 001.
        let a2 = buy_as("o-3", &btc, dec!(1));
        let a_file = dir.join(format!("{}.json", a.share.as_ref().unwrap().owner()));
        a.own.push(Reservation {
            order: a2.id.as_str().into(),
            amount: Notional::new(dec!(1)),
            created_at: 4_001,
            ended_at: None,
        });
        drop(a);
        let left = std::fs::read_to_string(&a_file).unwrap();
        assert!(left.contains(r#""ended_at":4001"#), "{left}");
        assert!(!left.contains("null"), "{left}");
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bot that crashed (its files left, no lock held) with a 1 500
    /// order still marked working: found dead at 1 000, the order is
    /// marked ended then and counts against reads sent up to 3 000
    /// (10 000 + 1 500 + 1 000 > 12 000), not after (10 000 + 1 500 fits
    /// with room); its files go once the reservation is 600 s old.
    #[test]
    fn a_dead_bots_reservation_ages_out() {
        let btc = spot("BTCUSDT", "BTC");
        let dir = crate::account_share::tests::temp_dir("dead-bot");
        let (t, c) = clock(1_000);
        let mut b = shared(&btc, &dir, &c);
        let dead = "p999999-5-0";
        std::fs::write(dir.join(format!("{dead}.live")), "").unwrap();
        std::fs::write(
            dir.join(format!("{dead}.json")),
            r#"{"version":1,"pid":999999,"quote":"USDT","orders":[{"order":"o-7","amount":"1500","created_at":5,"ended_at":null}]}"#,
        )
        .unwrap();
        read_btc(&mut b, &btc, dec!(10000));
        assert_eq!(
            refused(b.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000)), [])),
            Some(OVER_CAP)
        );
        set(&t, 3_001);
        read_btc(&mut b, &btc, dec!(10000));
        assert!(b.check(&btc, Qty::ZERO, &buy(&btc, dec!(1500)), []).is_ok());
        assert!(dir.join(format!("{dead}.json")).exists());
        set(&t, 1_000 + 600_001);
        read_btc(&mut b, &btc, dec!(10000));
        assert!(
            b.check(&btc, Qty::ZERO, &buy_as("o-2", &btc, dec!(1)), [])
                .is_ok()
        );
        assert!(!dir.join(format!("{dead}.json")).exists());
        assert!(!dir.join(format!("{dead}.live")).exists());
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A live bot's file that can't be read refuses opening orders (fail
    /// closed) rather than counting it as nothing.
    #[test]
    fn a_live_bots_unreadable_file_refuses() {
        let btc = spot("BTCUSDT", "BTC");
        let dir = crate::account_share::tests::temp_dir("unreadable");
        let (_t, c) = clock(1_000);
        let a = shared(&btc, &dir, &c);
        let mut b = shared(&btc, &dir, &c);
        let path = dir.join(format!("{}.json", a.share.as_ref().unwrap().owner()));
        std::fs::write(&path, "not json").unwrap();
        read_btc(&mut b, &btc, dec!(0));
        assert_eq!(
            refused(b.check(&btc, Qty::ZERO, &buy(&btc, dec!(1)), [])),
            Some(SHARE_FAILED)
        );
        drop((a, b));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_read_refuses_and_forgets_the_last() {
        let btc = spot("BTCUSDT", "BTC");
        let all = map(&[&btc]);
        let mut cap =
            AccountCap::new(Notional::new(dec!(1000000)), std::slice::from_ref(&btc)).unwrap();
        cap.observe(&candle(&btc, dec!(50000)));
        cap.record(cap.begin_read(), Ok(vec![]), &all).unwrap();
        assert_eq!(
            refused(cap.record(
                cap.begin_read(),
                Err(ExchangeError::Http("down".into())),
                &all
            )),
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
        assert_eq!(
            refused(cap.record(cap.begin_read(), Ok(held), &all)),
            Some(NO_PRICE)
        );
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
