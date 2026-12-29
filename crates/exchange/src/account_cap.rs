//! The per-account cap (`[limits] account_max`): the most a venue account
//! may hold, whoever placed the trades (other bots on the same key, the
//! app, a person). Live order routes only: a paper or backtest run has no
//! account, so its only limit is the bot's own budget (`engine::risk`).
//!
//! A broker holding an [`AccountCap`] checks it at submit, before any
//! order that could open or grow a position ([`exposure::opens`]): the
//! account's holdings (from the venue's own account read) + what every
//! other order open on the account could add (same read: [`VenueOrder`]),
//! what the bot's working orders could add and what this order adds,
//! valued like the bot's budget ([`exposure`]: at the last close), must
//! stay ≤ the cap.
//! Over it → [`ExchangeError::Rejected`], an order rejection the strategy
//! hears (`on_rejected`) and the run goes on.
//!
//! **Freshness.** The account is read again before an opening order when
//! the last read is older than [`ACCOUNT_CAP_MAX_AGE`] (5 s). A read is
//! the holdings and the account's open orders together (Binance spot
//! `/api/v3/account` 20 + `/api/v3/openOrders` without a symbol 80 = 100
//! of the 4 800 weight a minute budgeted: at most 12 reads a minute = 25%,
//! and only while opening orders keep coming; USDⓈ-M positionRisk 5 +
//! openOrders 40 + openAlgoOrders 40; OKX balance + orders-pending +
//! algo pending; eToro one portfolio read holds both, 60 a minute). 5 s
//! because a stale read misses what filled or was placed since: several
//! orders of one event share one read, the bot's own just-sent orders
//! being counted as working (and as reservations once ended).
//!
//! **Other orders on the account.** Every order the read finds open that
//! is not one of ours (matched by venue order id or client order id) adds
//! what it could add if it filled whole, valued like ours: a spot order by
//! what it would bring in (a buy its base, a sell its quote at its own
//! price; cash in the cap's quote = 0; an asset without a whitelisted pair
//! = unpriced, 0 + warning, as a holding), margined orders on a
//! whitelisted instrument by how much they could grow |position| together
//! against the account's position there (every buy filling, or every
//! sell: whichever grows it more; one at a time, reductions that together
//! flip it would count 0), on another
//! symbol by its own price × quantity when quoted in the cap's quote;
//! reduce-only orders nothing. Stops count whole (as if triggered). So
//! another bot's or a person's order already on the venue counts as soon
//! as it is placed, not only once filled: the race between bots on
//! different machines shrinks to the time between one's order and the
//! other's read.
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
//! **Concurrency.** Bots on one account (same key, network and venue:
//! [`AccountMax::share`]) share their reservations through a
//! [`ReservationStore`]: the check reads the others' reservations and
//! writes its own under the store's lock, so the sum of every bot's orders
//! stays ≤ the cap. The store is a folder on this machine ([`FileStore`]:
//! one file lock) or, with `[limits] share_url`, a Redis every machine
//! reaches ([`crate::share_redis::RedisStore`]: a fenced lease lock); the
//! counting is done here either way, in `Decimal`. Another bot's
//! reservation whose order the account read already shows open (same
//! client or venue order id) is not counted again. Without a shared
//! Redis, bots on different machines are coordinated only through the
//! venue: each counts the other's orders once they show in its account
//! read, so both can still overshoot when they decide within one read's
//! age of each other (one order each).

use crate::ExchangeError;
use crate::account_share::{Clock, FileStore, OwnerFile, Reservation, ReservationStore};
use crate::exposure;
use crate::streak::FailureStreak;
use bot_core::{
    Asset, Instrument, InstrumentId, MarketEvent, Notional, Order, OrderId, Price, Timestamp,
};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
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
    /// Where the reservations shared by every bot trading the same account
    /// are kept; `None` = this bot's own reservations only.
    pub share: Option<Share>,
}

/// Where an account's reservations are shared ([`ReservationStore`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Share {
    /// A folder every bot on this machine on the account meets in
    /// ([`FileStore`]).
    Dir(PathBuf),
    /// A Redis every bot on the account reaches, on any machine
    /// (`[limits] share_url`: [`crate::share_redis::RedisStore`]).
    Redis {
        /// `redis://` (loopback only) or `rediss://`, no password in it.
        url: String,
        /// From the env var `share_password_env` names.
        password: Option<crate::share_redis::SharePassword>,
        /// The account's hash (keys' values, network, venue): the key
        /// prefix. Never the key.
        account: String,
    },
}

impl AccountMax {
    /// A cap with no shared reservations.
    pub fn alone(max: Notional) -> Self {
        Self { max, share: None }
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

/// An order open on the venue account as an account read found it,
/// whoever placed it. The broker passes every one; [`AccountCap::record`]
/// skips the bot's own (matched by either id) and counts the rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VenueOrder {
    /// The venue's order id (a stop's algo id while untriggered).
    pub venue_id: String,
    /// The client order id it carries, where the venue has them.
    pub client_id: Option<String>,
    /// What it could add if it filled whole.
    pub adds: Adds,
}

/// What a [`VenueOrder`] could add to the account (module docs, Other
/// orders on the account).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Adds {
    /// What it would bring in, valued as a holding: a spot buy's base, a
    /// spot sell's quote, or an amount the venue's numbers value directly.
    Holding(Held),
    /// A signed quantity (+ buy, − sell) of a whitelisted margined
    /// instrument: what it grows |position| by against the account's
    /// position there, at the last close.
    Position {
        instrument: InstrumentId,
        qty: Decimal,
    },
    /// Nothing: a sale into the cap's quote, a reduce-only order.
    Nothing,
}

/// One account read: what the account holds and the orders open on it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountRead {
    pub held: Vec<Held>,
    pub orders: Vec<VenueOrder>,
}

/// A spot order as a venue lists it, for [`AccountCap::spot_order`].
#[derive(Clone, Copy, Debug)]
pub struct SpotOrder<'a> {
    /// The pair's base and quote assets.
    pub base: &'a str,
    pub quote: &'a str,
    pub side: bot_core::Side,
    /// Base units still to fill.
    pub qty: Decimal,
    /// Its own price (limit, or a stop's trigger when it has no limit).
    pub price: Option<Decimal>,
    /// Quote still to spend, for an order sized in the quote.
    pub budget: Option<Decimal>,
}

/// The last successful account read.
#[derive(Debug)]
struct LastRead {
    /// When it completed (freshness).
    at: Instant,
    /// When it was sent (reservations).
    started: ReadStart,
    /// Holdings + other orders, valued.
    value: Notional,
    /// Ids (venue and client) of the orders it found open that are not
    /// ours: another bot's reservation for one of them is already counted.
    visible: HashSet<String>,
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
    /// The last successful read.
    read: Option<LastRead>,
    closes: HashMap<InstrumentId, (Timestamp, Price)>,
    streak: FailureStreak,
    warned: HashSet<String>,
    clock: Clock,
    /// This bot's reservations: working, and ended ones not yet pruned.
    own: Vec<Reservation>,
    /// Shared with the account's other bots.
    share: Option<Arc<dyn ReservationStore>>,
    /// Other owners counting in another quote, warned once each.
    other_quotes: HashSet<String>,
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
            other_quotes: HashSet::new(),
            publish_streak: FailureStreak::default(),
        })
    }

    /// The cap `cfg` describes over `instruments` (as [`Self::new`]),
    /// joined to its shared reservations when it names some. The folder
    /// can't be opened or Redis can't be reached → a config error (the run
    /// doesn't start).
    pub async fn configured(
        cfg: &AccountMax,
        instruments: &[Instrument],
    ) -> Result<Self, ExchangeError> {
        let cap = Self::new(cfg.max, instruments)?;
        match &cfg.share {
            None => Ok(cap),
            Some(Share::Dir(dir)) => {
                let share =
                    FileStore::open(dir, cap.quote.as_str(), cap.clock.clone()).map_err(|e| {
                        ExchangeError::Config(format!(
                            "[limits] account_max: reservations folder {}: {e}",
                            dir.display()
                        ))
                    })?;
                Ok(cap.with_share(Arc::new(share)))
            }
            Some(Share::Redis {
                url,
                password,
                account,
            }) => {
                let store = crate::share_redis::RedisStore::open(
                    url,
                    password.as_ref(),
                    account,
                    cap.quote.as_str(),
                )
                .await
                .map_err(|e| {
                    ExchangeError::Config(format!("[limits] share_url: reservations: {e}"))
                })?;
                Ok(cap.with_share(Arc::new(store)))
            }
        }
    }

    /// Shares reservations with the account's other bots through `share`,
    /// and stamps them with its clock (Redis: the server's, common to
    /// every machine).
    pub fn with_share(mut self, share: Arc<dyn ReservationStore>) -> Self {
        self.clock = share.clock();
        self.share = Some(share);
        self
    }

    /// Reads time from `clock` instead of the system's (tests). A later
    /// [`Self::with_share`] takes its store's clock instead.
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
        balances
            .into_iter()
            .filter(|(asset, qty)| !qty.is_zero() && *asset != self.quote.as_str())
            .map(|(asset, qty)| self.spot_asset(asset, qty, instruments))
            .collect()
    }

    /// `qty` units of spot `asset` (not the quote) as [`Held`]: priced by a
    /// whitelisted `<asset><quote>` pair, else unpriced.
    fn spot_asset(
        &self,
        asset: &str,
        qty: Decimal,
        instruments: &HashMap<InstrumentId, Instrument>,
    ) -> Held {
        let quote = self.quote.as_str();
        // Two pairs of one coin in one quote on one venue don't
        // exist; pick deterministically anyway.
        let pair = instruments
            .values()
            .filter(|i| i.base.as_str() == asset && i.quote.as_str() == quote)
            .min_by_key(|i| i.id.to_string());
        match pair {
            Some(i) => Held::Priced {
                instrument: i.id.clone(),
                qty,
            },
            None => Held::Unpriced(asset.to_owned()),
        }
    }

    /// What open spot order `o` could add: what it would bring in (module
    /// docs). A buy brings its base (`qty`, or for a quote-sized one its
    /// budget: what it spends, when that is the cap's quote, else budget ÷
    /// its price); a sell brings `qty` × its price of the pair's quote. The
    /// cap's quote itself is cash (nothing); an amount that can't be
    /// worked out is unpriced (counted 0, warned, as a holding).
    pub fn spot_order(
        &self,
        o: SpotOrder<'_>,
        instruments: &HashMap<InstrumentId, Instrument>,
    ) -> Adds {
        let cap_quote = self.quote.as_str();
        let pair = format!("{}{}", o.base, o.quote);
        let (asset, qty) = match o.side {
            bot_core::Side::Buy => match o
                .budget
                .filter(|b| b.is_sign_positive() && o.qty.is_zero())
            {
                Some(budget) if o.quote == cap_quote => {
                    return Adds::Holding(Held::Valued(Notional::new(budget)));
                }
                Some(budget) => match o.price.filter(|p| p.is_sign_positive() && !p.is_zero()) {
                    Some(px) => (o.base, budget.checked_div(px).unwrap_or(Decimal::MAX)),
                    None => return Adds::Holding(Held::Unpriced(pair)),
                },
                None => (o.base, o.qty),
            },
            bot_core::Side::Sell => match o.price {
                Some(px) => (o.quote, o.qty.checked_mul(px).unwrap_or(Decimal::MAX)),
                None if o.quote == cap_quote => return Adds::Nothing,
                None => return Adds::Holding(Held::Unpriced(pair)),
            },
        };
        if asset == cap_quote || qty.is_zero() {
            return Adds::Nothing;
        }
        Adds::Holding(self.spot_asset(asset, qty, instruments))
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
            .as_ref()
            .is_none_or(|r| r.at.elapsed() > self.max_age)
    }

    /// Now, to be passed to [`Self::record`]: call just before sending the
    /// account read.
    pub fn begin_read(&self) -> ReadStart {
        ReadStart(self.clock.now())
    }

    /// Takes the outcome of an account read sent at `started`: values the
    /// holdings and every open order not in `own` (the bot's working
    /// orders' venue and client ids), keeps the total, or (a failed read)
    /// forgets the last one and refuses, warning once per streak. A
    /// whitelisted holding or order without a close yet refuses too.
    pub fn record(
        &mut self,
        started: ReadStart,
        read: Result<AccountRead, ExchangeError>,
        instruments: &HashMap<InstrumentId, Instrument>,
        own: &HashSet<String>,
    ) -> Result<(), ExchangeError> {
        let read = match read {
            Ok(r) => r,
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
        // The account's position per whitelisted instrument: what a
        // margined order grows (or reduces) |position| from.
        let mut positions: HashMap<&InstrumentId, Decimal> = HashMap::new();
        for h in &read.held {
            if let Held::Priced { instrument, qty } = h {
                let p = positions.entry(instrument).or_default();
                *p = p.saturating_add(*qty);
            }
        }
        let mut parts = Vec::with_capacity(read.held.len() + read.orders.len());
        for h in &read.held {
            match self.value_held(h, instruments) {
                Ok(n) => parts.push(n),
                Err(e) => {
                    self.read = None;
                    return Err(e);
                }
            }
        }
        let mut visible = HashSet::new();
        // Margined orders per instrument: (buys, sells) summed, judged
        // together below. One at a time against the account's position,
        // two sells that each only reduce a long but together flip it
        // would count 0.
        let mut margined: HashMap<&InstrumentId, (Decimal, Decimal)> = HashMap::new();
        for o in &read.orders {
            let ours =
                own.contains(&o.venue_id) || o.client_id.as_ref().is_some_and(|c| own.contains(c));
            if ours {
                continue;
            }
            visible.insert(o.venue_id.clone());
            visible.extend(o.client_id.iter().cloned());
            let value = match &o.adds {
                Adds::Nothing => Ok(Notional::ZERO),
                Adds::Holding(h) => self.value_held(h, instruments),
                Adds::Position { instrument, qty } => {
                    let (buys, sells) = margined.entry(instrument).or_default();
                    if *qty > Decimal::ZERO {
                        *buys = buys.saturating_add(*qty);
                    } else {
                        *sells = sells.saturating_add(*qty);
                    }
                    continue;
                }
            };
            match value {
                Ok(n) => parts.push(n),
                Err(e) => {
                    self.read = None;
                    return Err(e);
                }
            }
        }
        // Any subset of them may fill. |position| grows most when every
        // buy fills or every sell does (|x| is convex: the extremes of the
        // subset sums), so the growth is max(|held + buys|, |held +
        // sells|) − |held|: never less than what any subset adds.
        for (instrument, (buys, sells)) in margined {
            let (Some(i), Some(close)) = (instruments.get(instrument), self.close(instrument))
            else {
                self.read = None;
                return Err(ExchangeError::Rejected(NO_PRICE));
            };
            let held = positions.get(instrument).copied().unwrap_or_default();
            let grown = (held
                .saturating_add(buys)
                .abs()
                .max(held.saturating_add(sells).abs())
                - held.abs())
            .max(Decimal::ZERO);
            parts.push(
                i.checked_notional(bot_core::Qty::new(grown), close)
                    .map(Notional::abs)
                    .unwrap_or(Notional::new(Decimal::MAX)),
            );
        }
        self.read = Some(LastRead {
            at: Instant::now(),
            started,
            value: exposure::sum(parts),
            visible,
        });
        Ok(())
    }

    /// One holding's |value| in the quote: a whitelisted one at its last
    /// close (none yet → [`NO_PRICE`]), a venue-valued one as is, an
    /// unpriced one 0 (warned once per name).
    fn value_held(
        &mut self,
        h: &Held,
        instruments: &HashMap<InstrumentId, Instrument>,
    ) -> Result<Notional, ExchangeError> {
        match h {
            Held::Priced { instrument, qty } => {
                let (Some(i), Some(close)) = (instruments.get(instrument), self.close(instrument))
                else {
                    return Err(ExchangeError::Rejected(NO_PRICE));
                };
                Ok(i.checked_notional(bot_core::Qty::new(*qty), close)
                    .map(Notional::abs)
                    .unwrap_or(Notional::new(Decimal::MAX)))
            }
            Held::Valued(n) => Ok(n.abs()),
            Held::Unpriced(name) => {
                if self.warned.insert(name.clone()) {
                    tracing::warn!(asset = %name, "account holds or has an order for something the bot can't price: counted 0 against account_max");
                }
                Ok(Notional::ZERO)
            }
        }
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
    pub async fn sync<'a>(&mut self, working: impl IntoIterator<Item = &'a OrderId>) {
        if !self.end_missing(working) {
            return;
        }
        let Some(share) = self.share.clone() else {
            return;
        };
        match share.publish(&self.own).await {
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
    /// units; `client_id` = the client order id it will carry on the
    /// venue, if any) against the last read and, when it passes, reserves
    /// what it adds. Account value + what `working` (our orders still able to
    /// fill, each with its instrument and our position there) could add +
    /// our ended reservations that still count + the account's other bots'
    /// reservations that count + what `order` adds ≤ the cap. Exactly at
    /// the cap is allowed (as the bot's budget). Call [`Self::record`]
    /// first when [`Self::due`]. The others' reservations are read and
    /// ours written under the shared folder's lock: no other bot on this
    /// machine decides between the two.
    pub async fn check<'a>(
        &mut self,
        instrument: &Instrument,
        held: bot_core::Qty,
        order: &Order,
        client_id: Option<&str>,
        working: impl IntoIterator<Item = (&'a Instrument, bot_core::Qty, &'a Order)>,
    ) -> Result<(), ExchangeError> {
        let Some((started, account)) = self.read.as_ref().map(|r| (r.started, r.value)) else {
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
        let base = exposure::sum([account, ours, ended, adding]);
        let reservation = Reservation {
            order: order.id.as_str().to_owned(),
            amount: adding,
            created_at: self.clock.now(),
            ended_at: None,
            client_id: client_id.map(str::to_owned),
            venue_id: None,
        };
        let mut next: Vec<Reservation> = self
            .own
            .iter()
            .filter(|r| r.order != order.id.as_str())
            .cloned()
            .collect();
        next.push(reservation);
        let Some(share) = self.share.clone() else {
            if base > self.max {
                tracing::debug!(cap = %self.max.get(), account = %account.get(), working = %ours.get(), ended = %ended.get(), adding = %adding.get(), "account_max refuses order");
                return Err(ExchangeError::Rejected(OVER_CAP));
            }
            self.own = next;
            return Ok(());
        };
        let quote = self.quote.as_str().to_owned();
        let max = self.max;
        let empty = HashSet::new();
        let visible = self.read.as_ref().map_or(&empty, |r| &r.visible);
        let mut over: Option<Notional> = None;
        let mut other_quotes: Vec<String> = Vec::new();
        let decided = share
            .reserve(&mut |owners: &[OwnerFile]| {
                let mut others = Notional::ZERO;
                for f in owners {
                    if f.quote != quote {
                        other_quotes.push(f.owner.clone());
                        continue;
                    }
                    let counted = f
                        .orders
                        .iter()
                        .filter(|r| r.counts(started.0) && !r.visible_in(visible))
                        .map(|r| r.amount);
                    others = exposure::sum([others, exposure::sum(counted)]);
                }
                if exposure::sum([base, others]) > max {
                    over = Some(others);
                    None
                } else {
                    Some(next.clone())
                }
            })
            .await;
        for owner in other_quotes {
            if self.other_quotes.insert(owner.clone()) {
                tracing::warn!(other = %owner, "another bot on this account counts account_max in another quote: its reservations are skipped");
            }
        }
        match decided {
            Err(e) => Err(self.share_failed(&e)),
            Ok(_) if over.is_some() => {
                tracing::debug!(
                    cap = %self.max.get(),
                    account = %account.get(),
                    working = %ours.get(),
                    ended = %ended.get(),
                    others = %over.unwrap_or_default().get(),
                    adding = %adding.get(),
                    "account_max refuses order"
                );
                Err(ExchangeError::Rejected(OVER_CAP))
            }
            Ok(_) => {
                if let Some(n) = self.streak.ok() {
                    tracing::info!(failures = n, "account reservations readable again");
                }
                self.own = next;
                Ok(())
            }
        }
    }

    /// Notes the venue's id for our order `order` once the venue took it,
    /// so the account's other bots match our reservation to the order
    /// their account read shows (for a venue without client order ids:
    /// eToro). A failed write is a warning: the others then count the
    /// order twice a while, stricter, never looser.
    pub async fn placed(&mut self, order: &OrderId, venue_id: &str) {
        let Some(r) = self.own.iter_mut().find(|r| r.order == order.as_str()) else {
            return;
        };
        r.venue_id = Some(venue_id.to_owned());
        let Some(share) = self.share.clone() else {
            return;
        };
        if let Err(e) = share.publish(&self.own).await {
            tracing::warn!(error = %e, "account reservations not written: other bots count this order twice a while");
        }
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
        let Some(share) = self.share.as_ref() else {
            return;
        };
        let now = self.clock.now();
        for r in &mut self.own {
            r.ended_at.get_or_insert(now);
        }
        share.close(&self.own);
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

    /// A read of `held` and no open orders.
    pub(crate) fn holdings(held: Vec<Held>) -> AccountRead {
        AccountRead {
            held,
            orders: vec![],
        }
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
        cap.record(started, Ok(holdings(held)), &map(&[btc]), &HashSet::new())
            .unwrap();
    }

    /// Account: 0.1 BTC (close 50 000 = 5 000), 2 ETH (close 3 000 = 6 000),
    /// 100 BNB (no pair: 0), 4 000 USDT (cash). Total 11 000. Cap 12 000:
    /// a 1 000 buy reaches it exactly (allowed); 1 000.01 is past it.
    #[tokio::test]
    async fn values_the_account_and_allows_the_cap_exactly() {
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
        cap.record(cap.begin_read(), Ok(holdings(held)), &all, &HashSet::new())
            .unwrap();
        assert!(!cap.due());
        assert_eq!(
            refused(
                cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000.01)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        let first = buy(&btc, dec!(1000));
        assert!(cap.check(&btc, Qty::ZERO, &first, None, []).await.is_ok());
        // That 1 000 buy now works: 11 000 + 1 000 + 0.01 > 12 000.
        assert_eq!(
            refused(
                cap.check(
                    &eth,
                    Qty::ZERO,
                    &buy_as("o-2", &eth, dec!(0.01)),
                    None,
                    [(&btc, Qty::ZERO, &first)]
                )
                .await
            ),
            Some(OVER_CAP)
        );
    }

    /// Our own order fills after the last read and leaves the working list
    /// before the next: its reservation still counts against that read
    /// (sent at 1 000, before the end at 5 000), and against a read sent
    /// up to 2 s after the end (7 000), not one sent at 7 001.
    /// Cap 12 000, account 11 000.
    #[tokio::test]
    async fn an_ended_order_counts_until_a_read_sent_after_it() {
        let btc = spot("BTCUSDT", "BTC");
        let (t, c) = clock(1_000);
        let mut cap = AccountCap::new(Notional::new(dec!(12000)), std::slice::from_ref(&btc))
            .unwrap()
            .with_clock(c);
        cap.observe(&candle(&btc, dec!(50000)));
        read_btc(&mut cap, &btc, dec!(11000));
        assert!(
            cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000)), None, [])
                .await
                .is_ok()
        );
        set(&t, 5_000);
        cap.sync([]).await;
        // Stale read (11 000, no fill in it) + ended 1 000 + 500 = 12 500.
        assert_eq!(
            refused(
                cap.check(&btc, Qty::ZERO, &buy_as("o-2", &btc, dec!(500)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        // A read sent at 7 000 may still predate the fill: 11 500 + 1 000 + 500.
        set(&t, 7_000);
        read_btc(&mut cap, &btc, dec!(11500));
        assert_eq!(
            refused(
                cap.check(&btc, Qty::ZERO, &buy_as("o-2", &btc, dec!(500)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        // Sent at 7 001: holds the fill; 11 500 + 500 = 12 000, allowed.
        set(&t, 7_001);
        read_btc(&mut cap, &btc, dec!(11500));
        assert!(
            cap.check(&btc, Qty::ZERO, &buy_as("o-2", &btc, dec!(500)), None, [])
                .await
                .is_ok()
        );
    }

    /// Bot `cap` on a folder shared through `dir`, at `c`'s time.
    fn shared(btc: &Instrument, dir: &std::path::Path, c: &Clock) -> AccountCap {
        let mut cap = AccountCap::new(Notional::new(dec!(12000)), std::slice::from_ref(btc))
            .unwrap()
            .with_clock(c.clone())
            .with_share(Arc::new(FileStore::open(dir, "USDT", c.clone()).unwrap()));
        cap.observe(&candle(btc, dec!(50000)));
        cap
    }

    /// Two bots, one account (10 000 held), cap 12 000. A reserves 1 500;
    /// B's 1 000 is refused (10 000 + 1 500 + 1 000 = 12 500), its 500
    /// fits exactly (12 000). A's order is cancelled at 2 000: B still
    /// counts it against its read of 1 000, and against none sent after
    /// 4 000 (end + 2 s): then B's 1 500 fits beside its own working 500.
    #[tokio::test]
    async fn two_bots_on_one_account_stay_under_the_cap_together() {
        let btc = spot("BTCUSDT", "BTC");
        let dir = crate::account_share::tests::temp_dir("two-bots");
        let (t, c) = clock(1_000);
        let mut a = shared(&btc, &dir, &c);
        let mut b = shared(&btc, &dir, &c);
        read_btc(&mut a, &btc, dec!(10000));
        read_btc(&mut b, &btc, dec!(10000));
        let a1 = buy(&btc, dec!(1500));
        assert!(a.check(&btc, Qty::ZERO, &a1, None, []).await.is_ok());
        assert_eq!(
            refused(
                b.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        let b2 = buy_as("o-2", &btc, dec!(500));
        assert!(b.check(&btc, Qty::ZERO, &b2, None, []).await.is_ok());
        // A, its 1 500 still working, can't add even 0.01 (12 000 reached).
        assert_eq!(
            refused(
                a.check(
                    &btc,
                    Qty::ZERO,
                    &buy_as("o-2", &btc, dec!(0.01)),
                    None,
                    [(&btc, Qty::ZERO, &a1)]
                )
                .await
            ),
            Some(OVER_CAP)
        );
        set(&t, 2_000);
        a.sync([]).await;
        let b3 = buy_as("o-3", &btc, dec!(1500));
        assert_eq!(
            refused(
                b.check(&btc, Qty::ZERO, &b3, None, [(&btc, Qty::ZERO, &b2)])
                    .await
            ),
            Some(OVER_CAP)
        );
        set(&t, 4_001);
        read_btc(&mut b, &btc, dec!(10000));
        assert!(
            b.check(&btc, Qty::ZERO, &b3, None, [(&btc, Qty::ZERO, &b2)])
                .await
                .is_ok()
        );
        // B's own two now fill the cap: 10 000 + 500 + 1 500 = 12 000.
        assert_eq!(
            refused(
                b.check(
                    &btc,
                    Qty::ZERO,
                    &buy_as("o-4", &btc, dec!(0.01)),
                    None,
                    [(&btc, Qty::ZERO, &b2), (&btc, Qty::ZERO, &b3)]
                )
                .await
            ),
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
            client_id: None,
            venue_id: None,
        });
        drop(a);
        let left = std::fs::read_to_string(&a_file).unwrap();
        assert!(left.contains(r#""ended_at":4001"#), "{left}");
        assert!(!left.contains("null"), "{left}");
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two bots, one account (10 000 held), cap 13 000. A reserves 1 500
    /// (client id `tbA-o-1`) and 1 000 (no client id; eToro-like: venue
    /// id 77 noted once placed). B's read shows both open (0.03 BTC = 1 500
    /// and 0.02 BTC = 1 000 at close 50 000): they count there, A's
    /// reservations for them don't count again: 12 500 + 500 = 13 000 fits;
    /// counted twice it would be 15 500.
    #[tokio::test]
    async fn a_reservation_whose_order_the_read_shows_counts_once() {
        let btc = spot("BTCUSDT", "BTC");
        let dir = crate::account_share::tests::temp_dir("visible");
        let (_t, c) = clock(1_000);
        let mut a = shared(&btc, &dir, &c);
        let mut b = shared(&btc, &dir, &c);
        a.max = Notional::new(dec!(13000));
        b.max = Notional::new(dec!(13000));
        read_btc(&mut a, &btc, dec!(10000));
        let a1 = buy(&btc, dec!(1500));
        assert!(
            a.check(&btc, Qty::ZERO, &a1, Some("tbA-o-1"), [])
                .await
                .is_ok()
        );
        let a2 = buy_as("o-2", &btc, dec!(1000));
        assert!(
            a.check(&btc, Qty::ZERO, &a2, None, [(&btc, Qty::ZERO, &a1)])
                .await
                .is_ok()
        );
        a.placed(&a2.id, "77").await;
        let open = |venue: &str, client: Option<&str>, qty| VenueOrder {
            venue_id: venue.into(),
            client_id: client.map(str::to_owned),
            adds: Adds::Holding(Held::Priced {
                instrument: btc.id.clone(),
                qty,
            }),
        };
        let read = AccountRead {
            held: vec![Held::Priced {
                instrument: btc.id.clone(),
                qty: dec!(0.2),
            }],
            orders: vec![
                open("9", Some("tbA-o-1"), dec!(0.03)),
                open("77", None, dec!(0.02)),
            ],
        };
        b.record(b.begin_read(), Ok(read), &map(&[&btc]), &HashSet::new())
            .unwrap();
        assert_eq!(
            refused(
                b.check(&btc, Qty::ZERO, &buy(&btc, dec!(500.01)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        assert!(
            b.check(&btc, Qty::ZERO, &buy(&btc, dec!(500)), None, [])
                .await
                .is_ok()
        );
        drop((a, b));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The account holds 2 BTC (long, a margined position) at close 100 =
    /// 200; foreign orders on it: sell 3, sell 3, buy 1. Each sell alone
    /// only reduces (|2 − 3| = 1 < 2) and counted 0; both fill → short 4:
    /// |position| grows by 2 = 200 (all buys: |2 + 1| = 3, grows 1). So
    /// 200 + 200 + the order ≤ 1000: a 600 buy fits, 600.01 doesn't.
    #[tokio::test]
    async fn margined_orders_that_flip_together_count_together() {
        let btc = spot("BTCUSDT", "BTC");
        let mut cap =
            AccountCap::new(Notional::new(dec!(1000)), std::slice::from_ref(&btc)).unwrap();
        cap.observe(&candle(&btc, dec!(100)));
        let o = |venue: &str, qty: Decimal| VenueOrder {
            venue_id: venue.into(),
            client_id: None,
            adds: Adds::Position {
                instrument: btc.id.clone(),
                qty,
            },
        };
        let read = AccountRead {
            held: vec![Held::Priced {
                instrument: btc.id.clone(),
                qty: dec!(2),
            }],
            orders: vec![o("1", dec!(-3)), o("2", dec!(-3)), o("3", dec!(1))],
        };
        cap.record(cap.begin_read(), Ok(read), &map(&[&btc]), &HashSet::new())
            .unwrap();
        assert_eq!(
            refused(
                cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(600.01)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        assert!(
            cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(600)), None, [])
                .await
                .is_ok()
        );
    }

    /// The bot's own orders in the read (by venue or client id) are
    /// skipped: the broker's working list counts them.
    #[tokio::test]
    async fn the_bots_own_open_orders_are_not_counted_from_the_read() {
        let btc = spot("BTCUSDT", "BTC");
        let mut cap =
            AccountCap::new(Notional::new(dec!(1000)), std::slice::from_ref(&btc)).unwrap();
        cap.observe(&candle(&btc, dec!(100)));
        let o = |venue: &str, client: Option<&str>| VenueOrder {
            venue_id: venue.into(),
            client_id: client.map(str::to_owned),
            adds: Adds::Holding(Held::Priced {
                instrument: btc.id.clone(),
                qty: dec!(5),
            }),
        };
        let read = AccountRead {
            held: vec![],
            orders: vec![o("1", None), o("2", Some("tbme-o-2")), o("3", Some("web"))],
        };
        let own: HashSet<String> = ["1".to_owned(), "tbme-o-2".to_owned()].into();
        cap.record(cap.begin_read(), Ok(read), &map(&[&btc]), &own)
            .unwrap();
        // Only order 3 counts: 500; 500 more fits, 500.01 doesn't.
        assert_eq!(
            refused(
                cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(500.01)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        assert!(
            cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(500)), None, [])
                .await
                .is_ok()
        );
    }

    /// Spot orders by what they bring in, cap quote USDT, BTC and ETH
    /// whitelisted: a BTC-USDT buy of 2 → 2 BTC; an ETH-BTC sell of 3 at
    /// 0.05 → 0.15 BTC; an ETH-BTC buy of 1 → 1 ETH; a BTC-USDT sell →
    /// cash (nothing); a SOL-USDT buy → SOL unpriced; a quote-sized
    /// BTC-USDT buy of 40 left → 40; a quote-sized SOL-BTC buy without a
    /// price → unpriced.
    #[test]
    fn a_spot_order_counts_what_it_brings_in() {
        use bot_core::Side::{Buy, Sell};
        let btc = spot("BTCUSDT", "BTC");
        let eth = spot("ETHUSDT", "ETH");
        let all = map(&[&btc, &eth]);
        let cap = AccountCap::new(Notional::new(dec!(1)), &[btc.clone(), eth.clone()]).unwrap();
        let o = |base, quote, side, qty, price, budget| {
            cap.spot_order(
                SpotOrder {
                    base,
                    quote,
                    side,
                    qty,
                    price,
                    budget,
                },
                &all,
            )
        };
        let priced = |i: &Instrument, qty| {
            Adds::Holding(Held::Priced {
                instrument: i.id.clone(),
                qty,
            })
        };
        assert_eq!(
            o("BTC", "USDT", Buy, dec!(2), Some(dec!(90)), None),
            priced(&btc, dec!(2))
        );
        assert_eq!(
            o("ETH", "BTC", Sell, dec!(3), Some(dec!(0.05)), None),
            priced(&btc, dec!(0.15))
        );
        assert_eq!(
            o("ETH", "BTC", Buy, dec!(1), Some(dec!(0.05)), None),
            priced(&eth, dec!(1))
        );
        assert_eq!(
            o("BTC", "USDT", Sell, dec!(1), Some(dec!(120)), None),
            Adds::Nothing
        );
        assert_eq!(
            o("SOL", "USDT", Buy, dec!(3), Some(dec!(150)), None),
            Adds::Holding(Held::Unpriced("SOL".into()))
        );
        assert_eq!(
            o("BTC", "USDT", Buy, dec!(0), None, Some(dec!(40))),
            Adds::Holding(Held::Valued(Notional::new(dec!(40))))
        );
        assert_eq!(
            o("SOL", "BTC", Buy, dec!(0), None, Some(dec!(1))),
            Adds::Holding(Held::Unpriced("SOLBTC".into()))
        );
    }

    type Shared = Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, (bool, crate::account_share::OwnerFile)>,
        >,
    >;

    /// Bot `owner` on the in-memory store `shared` (any backend's rule),
    /// counting in `quote`, cap 12 000, BTC close 50 000.
    fn on_memory(
        btc: &Instrument,
        shared: &Shared,
        owner: &str,
        quote: &str,
        c: &Clock,
    ) -> AccountCap {
        let store = crate::account_share::tests::MemoryStore::join(shared, owner, quote, c.clone());
        let mut cap = AccountCap::new(Notional::new(dec!(12000)), std::slice::from_ref(btc))
            .unwrap()
            .with_share(Arc::new(store));
        cap.observe(&candle(btc, dec!(50000)));
        cap
    }

    /// The counting rule through the store trait, no file and no network:
    /// account 10 000, cap 12 000. A reserves 1 500; B's 1 000 is refused
    /// (12 500), its 500 fits (12 000). C counts in USDC: its 9 999 is
    /// skipped (warned), not summed. A dies at 2 000 with its 1 500 still
    /// working: B marks it ended then and counts it against reads sent up
    /// to 4 000, so B's 1 500 is refused at a read of 4 000 and fits at
    /// 4 001 (10 000 + B's own 500 + 1 500 = 12 000).
    #[tokio::test]
    async fn bots_share_reservations_through_any_store() {
        let btc = spot("BTCUSDT", "BTC");
        let shared: Shared = Default::default();
        let (t, c) = clock(1_000);
        let mut a = on_memory(&btc, &shared, "a", "USDT", &c);
        let mut b = on_memory(&btc, &shared, "b", "USDT", &c);
        let mut usdc = on_memory(&btc, &shared, "c", "USDC", &c);
        read_btc(&mut usdc, &btc, dec!(0));
        assert!(
            usdc.check(&btc, Qty::ZERO, &buy(&btc, dec!(9999)), None, [])
                .await
                .is_ok()
        );
        read_btc(&mut a, &btc, dec!(10000));
        read_btc(&mut b, &btc, dec!(10000));
        let a1 = buy(&btc, dec!(1500));
        assert!(a.check(&btc, Qty::ZERO, &a1, None, []).await.is_ok());
        assert_eq!(
            refused(
                b.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        let b2 = buy_as("o-2", &btc, dec!(500));
        assert!(b.check(&btc, Qty::ZERO, &b2, None, []).await.is_ok());
        // A dies: no heartbeat, no file lock.
        set(&t, 2_000);
        shared.lock().unwrap().get_mut("a").unwrap().0 = false;
        let b3 = buy_as("o-3", &btc, dec!(1500));
        set(&t, 4_000);
        read_btc(&mut b, &btc, dec!(10000));
        set(&t, 2_000);
        assert_eq!(
            refused(
                b.check(&btc, Qty::ZERO, &b3, None, [(&btc, Qty::ZERO, &b2)])
                    .await
            ),
            Some(OVER_CAP)
        );
        let ended = shared.lock().unwrap()["a"].1.orders[0].ended_at;
        assert_eq!(ended, Some(2_000), "marked ended when found dead");
        set(&t, 4_001);
        read_btc(&mut b, &btc, dec!(10000));
        assert!(
            b.check(&btc, Qty::ZERO, &b3, None, [(&btc, Qty::ZERO, &b2)])
                .await
                .is_ok()
        );
        drop((a, b, usdc));
    }

    /// A store that can't be reached or locked refuses opening orders
    /// (fail closed) and keeps nothing of the refused order.
    #[tokio::test]
    async fn a_failing_store_refuses() {
        #[derive(Debug)]
        struct Down;
        #[async_trait::async_trait]
        impl ReservationStore for Down {
            fn owner(&self) -> &str {
                "down"
            }
            fn quote(&self) -> &str {
                "USDT"
            }
            fn clock(&self) -> Clock {
                Clock::from_fn(|| 1_000)
            }
            async fn reserve(
                &self,
                _: &mut crate::account_share::Decide<'_>,
            ) -> std::io::Result<bool> {
                Err(std::io::Error::other("connection refused"))
            }
            async fn publish(&self, _: &[Reservation]) -> std::io::Result<()> {
                Err(std::io::Error::other("connection refused"))
            }
            fn close(&self, _: &[Reservation]) {}
        }
        let btc = spot("BTCUSDT", "BTC");
        let mut cap = AccountCap::new(Notional::new(dec!(12000)), std::slice::from_ref(&btc))
            .unwrap()
            .with_share(Arc::new(Down));
        cap.observe(&candle(&btc, dec!(50000)));
        read_btc(&mut cap, &btc, dec!(0));
        assert_eq!(
            refused(
                cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(1)), None, [])
                    .await
            ),
            Some(SHARE_FAILED)
        );
        assert!(cap.own.is_empty());
    }

    /// A bot that crashed (its files left, no lock held) with a 1 500
    /// order still marked working: found dead at 1 000, the order is
    /// marked ended then and counts against reads sent up to 3 000
    /// (10 000 + 1 500 + 1 000 > 12 000), not after (10 000 + 1 500 fits
    /// with room); its files go once the reservation is 600 s old.
    #[tokio::test]
    async fn a_dead_bots_reservation_ages_out() {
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
            refused(
                b.check(&btc, Qty::ZERO, &buy(&btc, dec!(1000)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        set(&t, 3_001);
        read_btc(&mut b, &btc, dec!(10000));
        assert!(
            b.check(&btc, Qty::ZERO, &buy(&btc, dec!(1500)), None, [])
                .await
                .is_ok()
        );
        assert!(dir.join(format!("{dead}.json")).exists());
        set(&t, 1_000 + 600_001);
        read_btc(&mut b, &btc, dec!(10000));
        assert!(
            b.check(&btc, Qty::ZERO, &buy_as("o-2", &btc, dec!(1)), None, [])
                .await
                .is_ok()
        );
        assert!(!dir.join(format!("{dead}.json")).exists());
        assert!(!dir.join(format!("{dead}.live")).exists());
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A live bot's file that can't be read refuses opening orders (fail
    /// closed) rather than counting it as nothing.
    #[tokio::test]
    async fn a_live_bots_unreadable_file_refuses() {
        let btc = spot("BTCUSDT", "BTC");
        let dir = crate::account_share::tests::temp_dir("unreadable");
        let (_t, c) = clock(1_000);
        let a = shared(&btc, &dir, &c);
        let mut b = shared(&btc, &dir, &c);
        let path = dir.join(format!("{}.json", a.share.as_ref().unwrap().owner()));
        std::fs::write(&path, "not json").unwrap();
        read_btc(&mut b, &btc, dec!(0));
        assert_eq!(
            refused(
                b.check(&btc, Qty::ZERO, &buy(&btc, dec!(1)), None, [])
                    .await
            ),
            Some(SHARE_FAILED)
        );
        drop((a, b));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_read_refuses_and_forgets_the_last() {
        let btc = spot("BTCUSDT", "BTC");
        let all = map(&[&btc]);
        let mut cap =
            AccountCap::new(Notional::new(dec!(1000000)), std::slice::from_ref(&btc)).unwrap();
        cap.observe(&candle(&btc, dec!(50000)));
        cap.record(
            cap.begin_read(),
            Ok(holdings(vec![])),
            &all,
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(
            refused(cap.record(
                cap.begin_read(),
                Err(ExchangeError::Http("down".into())),
                &all,
                &HashSet::new()
            )),
            Some(READ_FAILED)
        );
        assert!(cap.due());
        assert_eq!(
            refused(
                cap.check(&btc, Qty::ZERO, &buy(&btc, dec!(10)), None, [])
                    .await
            ),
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
            refused(cap.record(cap.begin_read(), Ok(holdings(held)), &all, &HashSet::new())),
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
