# Architecture

This document explains how the bot is put together and why. The rules it
relies on are enforced by code and tests; where a rule matters, the test
that pins it is named.

## Contents

- [Design goals](#design-goals)
- [Data flow](#data-flow)
- [Crates](#crates)
- [Core types](#core-types)
- [The engine loop](#the-engine-loop)
- [Providers, feeds and brokers](#providers-feeds-and-brokers)
- [Backtest fill model](#backtest-fill-model)
- [Backtest report](#backtest-report)
- [Binance](#binance)
- [Perpetual futures](#perpetual-futures)
- [eToro](#etoro)
- [MAX (MaiCoin)](#max-maicoin)
- [OKX](#okx)
- [Bybit](#bybit)
- [Hyperliquid](#hyperliquid)
- [Alpaca](#alpaca)
- [Data sources](#data-sources)
- [Books: journal, ledger, holdings](#books-journal-ledger-holdings)
- [Restarts](#restarts)
- [Paper books on disk](#paper-books-on-disk)
- [Reconcile](#reconcile)
- [Audit](#audit)
- [Replay: explaining a decision](#replay-explaining-a-decision)
- [Shutdown](#shutdown)
- [Observability](#observability)
- [Dashboard: how the page stays current](#dashboard-how-the-page-stays-current)
- [The live gate](#the-live-gate)
- [Configuration](#configuration)
- [Strategies and how they are loaded](#strategies-and-how-they-are-loaded)
- [Console](#console)
- [Where the design is headed](#where-the-design-is-headed)

## Design goals

1. **Backtest equals live.** One `Strategy` trait, one engine loop. A
   backtest swaps only the provider: cached candles plus a simulated broker,
   instead of a WebSocket feed plus a real one. That identity is the whole
   correctness story. A backtest is only evidence about live behaviour if
   the code paths are the same.
2. **Correct money.** Every price, quantity, balance and fee is an exact
   decimal. Binary floats lose fractions of a cent, and those losses
   compound over thousands of trades.
3. **No lookahead, by construction.** The engine is event-driven: a
   strategy is called once per event and can see only what has already
   happened. A vectorized design over a full price table would make peeking
   at future rows easy and invisible.
4. **Safe by default.** Every default points at fake money. Real money needs
   three independent deliberate steps.
5. **Room to grow.** Venues, asset classes and strategy-loading mechanisms
   can be added without reshaping what exists.

## Data flow

Data flows one way. A strategy only decides; the provider is the only part
that differs between backtest and live.

```
Provider (BinanceSpot | Backtest) ── supplies ──> MarketData + Broker

MarketData ──MarketEvent──> Engine loop ──> Strategy.on_event() ──Signal──> Risk ──Order──> Broker
                                 ▲                                                          │
                            Context (positions, history, open orders, params) <───Fill──────┘
                                                                                     └─> Books (SQLite / MySQL)
```

## Crates

| Crate | Role | Depends on |
|---|---|---|
| `core` (package `bot-core`) | Money newtypes, ids, `Instrument`, `Candle`, `Order`, `Fill`, `Position`, `MarketEvent`, `Signal`. No I/O. | — |
| `strategy` | `Strategy` trait, `Context`, registry, indicators (ATR, return volatility, EMA), built-in strategies | core |
| `storage` | Repository traits and their SeaORM implementation | core, migration |
| `exchange` | `Provider` / `MarketData` / `Broker` traits, the paper brokers (spot, perpetual), Binance spot and USDⓈ-M, eToro, MAX, OKX, Bybit, Hyperliquid | core, storage |
| `engine` | The event loop and risk checks | core, strategy, exchange |
| `backtest` | Kline cache, `BacktestProvider`, report | core, engine, exchange, strategy |
| `api` | Read-only HTTP API over live state and the books | core, engine, storage |
| `cli` | The binary: config, the live gate, signals, metrics, the API | everything |
| `migration` | Schema migrations | sea-orm-migration |

## Core types

**Money.** `Price`, `Qty` and `Notional` wrap `Decimal`. There is
deliberately no `Qty * Price`: converting units is an instrument's job
(below). Serde reads them only from strings, because a JSON or TOML number
would become a float before `Decimal` saw it.

**Ids.** `InstrumentId` is `venue:SYMBOL` (`binance:BTCUSDT`), with case
normalized.

**Validated types.** `Instrument`, `Candle`, `Quote`, `Order` and `Fill` are
built only from a `*Spec` struct through a checking constructor, and expose
their fields read-only. Any value of these types has passed validation.

**Instrument.** All asset-class arithmetic lives here: `notional`,
`qty_for`, `settlement`, `round_qty` (toward zero, to the lot),
`round_price` (toward the passive side, to the tick), and `check_order`
(the venue's filters). A broker submits orders and reports fills; it never
values anything. When equities and options arrive, their multipliers and
settlement rules go here and callers don't change.

**Fees.** `Fee::Base`, `Fee::Quote` or `Fee::Other { asset, amount, value }`.
Binance charges a buy's fee in the base asset, a sell's in the quote asset,
or both in BNB when the BNB discount is on. `value` is a third-asset fee
converted to the instrument's quote asset; an unvalued `Other` fee is
rejected by position accounting rather than ignored.

**Position.** Average cost, fees included. The total `cost_basis` is stored
and the average derived, so no rounding accumulates. v1 positions are
non-negative spot inventory, but the sign is a runtime policy
(`Instrument::allows_short`, checked by `Position::check_against`), not a
type rule. A perpetual (`AssetClass::Perpetual`) reuses the type signed:
its basis is the signed entry notional (so the average is the entry price
the venue's liquidation maths uses), a fill against it closes first and
flips with the rest, and fees and funding go to realized P&L.

**MarketEvent.** `Candle`, `Backfill` (a late bar: history, never a
decision), `Quote`, `SessionOpen`, `SessionClose`, `CorporateAction`,
`Delisting`, `TradingStatus`, and for perpetuals `Funding` and `Mark` (a
mark-price bar, used for liquidation; strategies ignore it); marked
`#[non_exhaustive]`. Sessions and corporate actions are not emitted yet:
they exist so adding them is additive. A candle's timestamp is its close
time, because that is when the bar is known.

`Indicator` carries one value of a market-wide series that isn't an
instrument (VIX, the S&P 500, a credit spread): its series name, the day
it describes, the value, and `known_at`, when it became public, which is
the event's time. Building one refuses a value said to be known before its
day ended, since no source publishes a day's close earlier. The engine
keeps each series' last `history_len` values in the `Context`
(`indicator`, `indicator_history`; a revised day replaces its value);
brokers ignore it. `check_lookahead_with_events` doubles every value known
after each cut, so a strategy reading one early fails the check like a
candle peek does.

`backtest --indicators` delivers them from the `fetch-macro` cache. The
cache records the day a value describes, not when it was published (the
sources don't say), so the replay assumes a delay: day D is known at D +
2 days, 00:00 UTC. Cboe posts in the US evening and FRED the next US
morning, so D + 1 would be early; and early is the costly error (the
backtest trades on news no live run had), while late only delays a
reaction. A run with `[indicators] series` gets them through
`cli::macro_live`: a feed wrapper over any provider that downloads the
series every `poll_minutes` into the same cache and releases day D just
before the first market event at or after its known time (D + 2 days
00:00 UTC; the weekly `stlfsi`, posted five or six days after the Friday
it is dated by, D + 7; the Fed's daily rates (H.15, posted the next
business day), 2 days after the next weekday; the weekly dollar index (H.10,
Mondays), 2 days after the following Monday; Crypto Fear & Greed,
published just after 00:00 UTC on its own day, D + 1; net liquidity
(Wednesday levels of the H.4.1, out Thursday or Friday), D + 3; one function,
`macro_data::known_at`, for both; a value dated before its series was
first published (`stlfsi` 2022-11-10, `usd_broad` 2019-02-04: built later
with hindsight) counts as known only from the day after the launch) (ties go
to the indicator, as in the backtest's merge), so live and backtest show
the strategy the same value at the same decision. A value downloaded
after that time goes out before the next event, stamped with the previous
event's time (the stream never runs backwards). The whole cache is queued
before the first event; of one release only the newest `history_len` days
per series go out (the context would drop the rest). A test runs one cache
both ways and compares what the strategy saw at every bar.

`Filing` carries an SEC 8-K of a whitelisted US stock's issuer: form,
items (`1.03` bankruptcy, `3.01` listing notice, …), accession number,
EDGAR's acceptance time and `known_at` (the event's time, never before
acceptance). `Depeg { asset, depegged, price, ts }` says a quote
stablecoin left or regained its US dollar peg. Both come from keyless
sources with a cache, `cli::filings` (SEC EDGAR, with the `User-Agent` SEC
asks for in env `SEC_USER_AGENT`) and `cli::depeg` (Bitstamp's hourly
USDT/USD and USDC/USD), and both are stamped by a fixed rule so a backtest
and a run agree: a filing is known 15 minutes after acceptance (a run polls
at least every 10), a reference bar 10 minutes after its close (a run polls
at least every 8). Depegged = `bars` consecutive closes more than
`threshold` from $1 (default 2 closes, 2%; on 2021–2026 history that trips
only for USDC in March 2023), pegged again after `bars` within it.
`backtest --filings AAPL,… --depeg USDT` replays the caches (downloading a
missing or stale one first); a run with `[filings]` / `[depeg]` gets them
through `cli::guard_live`, a feed wrapper with the indicator wrapper's rule
(cache queued before the first event, each event just before the first
market event at or after its time, late ones stamped with the previous
event's time, re-reads deduplicated by key). A test runs the same caches
both ways and compares what the strategy saw and what the engine refused
at every bar; `check_lookahead_with_events` toggles item 1.03 on filings
and flips depegs after each cut. Scripts read the same view as built-ins
(`ctx.filings(id)`, `filed(id, item)`, `depegged(asset)`,
`quote_depegged(id)`: Rhai and Lua, shared through the script `View`),
and the console's backtest form has the flags' fields (its lookahead check
replays them too).

**Signals.** `Submit` (market, limit, stop, stop-limit; sized in base or
by a quote budget), `Cancel` by order id, and `Reduce`: reduce-only, sent
to the venue as such (`reduceOnly`), refused by every broker if it exceeds
the position it faces, and never refused as opening on a delisting coin.
`AdjustMargin` moves quote into or out of an isolated perpetual's margin
(no order; the broker applies or refuses it at once). More margin pushes
the liquidation price away, so a backtest that adds it loses later and
more, not less. `Transfer { from, to, amount }` moves quote between two
venues' wallets (spot `binance` and futures `binance-usdm`), also at once;
the engine refuses venues outside the whitelist, and only the backtest's
hedge broker implements it (every other broker refuses: no live transfer
yet).

## The engine loop

`engine::run(provider, strategy, params, config)` runs until the feed ends
or something fails. Before the first event, the context gets the broker's
position for every whitelisted instrument (always flat in a backtest; a
live broker's stored holdings), and then `on_start` runs. For each event:

1. **Order check.** Event time must not go backwards, or the run stops.
2. **Settle.** The broker settles pending orders against the *new* event.
   An order decided on an earlier event fills no earlier than this one.
3. **Fills.** Open orders are refreshed from the broker. For each fill, the
   context's position is updated and `on_fill` runs, *before* the event
   joins the history: a fill at a candle's open must not see that candle's
   close.
4. **Decide.** The event joins the history (at most `history_len` closed
   candles per instrument) and reaches `on_event`.
5. **Route.** Signals go through risk to the broker, stamped with this
   event's time.

Risk (v1) checks the whitelist, sizes orders (converting a quote amount to
base at the order price, except a market buy, which keeps its quote budget),
rounds to lot and tick in the direction that is never more aggressive, and
applies `check_order`. A market order is sized and checked at the last close
rounded to tick against the trader (a buy up, a sell down): it sends no
price, and a historical close can be off today's tick. Order ids are deterministic (`o-1`, `o-2`, …), so two
runs over the same data produce identical orders.

**Delistings.** A venue that schedules a coin's delisting sends a
`MarketEvent::Delisting` with the time. A coin that can no longer be traded
must not be held into its delisting: what's left can only be withdrawn or
written off. So from the announcement, risk refuses new buys of it, and
from a set time before it (`delist_exit_hours`, default 24) the engine
itself cancels the strategy's orders on the coin and, once none is
working, sells the holding at market, retrying each event until flat.
The engine does this, not each strategy, so no strategy can forget to.
Strategies also see the schedule (`Context::delisting`) and can leave
earlier on their own terms; the built-ins do. Multi-coin strategies stop
waiting for a coin's candle once it is delisted (waiting would halt them
for good), target it at 0 and choose among the rest; `ratio_hop` rotates
out of it even below its ratchet; `grid` winds down. A backtest replays the same event, so the
exit is part of every backtest too.

**Filings and depegs.** The engine gates on them as on a delisting
announcement, whatever the strategy does (`EngineConfig::filings`,
`EngineConfig::depeg`). For a window after an 8-K reporting item 1.03
(bankruptcy or receivership; default 365 days, about a Chapter 11 case;
the confirmation of a plan is filed under 1.03 too and restarts it) risk
refuses orders that would open or add on the stock: equity in a bankrupt
issuer is usually cancelled or close to it. Item 3.01 (a delisting notice,
or a failure to meet a listing rule) does the same only when switched on
(`listing_notice`, off by default): it is also filed for a voluntary move
between exchanges, a false alarm that would cost the window's entries. While a quote coin is depegged, orders that
open or add on instruments priced in it are refused: their price moves
with the coin, so a trend rule would read the quote's fall as the base's
rise. Orders that reduce always go through. "Open or add" is one rule
for every such guard (`exchange::exposure::opens_by`: delisting, filings,
depeg, daily loss, stale data, and `account_max` in the brokers): a buy
unless it only covers a short, a sell unless it only reduces a long (on a
class that can be shorted; a spot sell never opens), and an order bigger
than the position it faces opens the other side (a flip), sized in base
(a quote budget at its limit, else the last close). Optional exits close the
position like the delisting exit (`exit_on_bankruptcy`, `[depeg] exit`);
a spot sell in a depegged coin is paid in that coin, so the depeg exit
cuts price exposure, not exposure to the coin. Strategies see both
(`Context::filings`, `filed`, `depegged`, `quote_depegged`).

A run holds one quote and no strategy can leave it, so the exposure is
made visible and, optionally, actionable. `Broker::quote_cash` (spot
paper: balance and spendable; perp paper: wallet plus isolated margins and
available; venue brokers: none) feeds `Snapshot::quote_exposure` (per
quote of the whitelist: depegged, cash, Σ |notional| of the positions
quoted in it; `/status`, the dashboard, `tradebot_quote_depegged` /
`tradebot_quote_exposure`) and `RunReport::depegs` (each spell with the
cash at its start and end; a backtest prints them). `DepegGate::exit_to`
names a whitelisted pair of another stablecoin quoted in the run's quote
(USDCUSDT in a USDT run): once the quote is depegged and every other
position quoted in it is closed with nothing working, the engine buys it
at market for `quote_cash().spendable`, engine-own like the other exits,
once per depeg (reset when the peg is back); refused (a rejection) when
its base is depegged too or the broker reports no cash. Buying USDC with
USDT on USDCUSDT is an ordinary buy of a whitelisted instrument, so the
one-quote rule (cash ledger, exposure, account cap) is untouched. The
config refuses `exit_to` off local paper routes (`preflight::route`).

**Kill switch.** An optional drawdown limit for the whole run
(`[engine] kill_drawdown` and `kill_capital`). The engine knows positions
and prices but not the account's cash, so it measures equity as the
capital plus the run's P&L: realized (fees and funding included) plus open
positions at their last close. When equity falls the set fraction below
its peak, the strategy is muted for good and the engine closes everything
the way the delisting exit closes one coin (cancel, then reduce-only market
orders, retried each event); when all is flat the run ends. A live run
then exits with an error and leaves a marker that refuses the next start,
so a supervisor's automatic restart can't trade on; a person clears it.
Backtests apply the same rule (`--kill-drawdown`).

**Daily loss limit.** An optional loss cap per UTC day (`[engine]
daily_loss`, an amount in the quote; backtests `--daily-loss`). The
engine measures the run's P&L as the kill switch does, at every candle
before the strategy decides on it, and compares it with the P&L at the
last candle before the UTC day began (`engine::DailyLoss`,
`risk::daily_loss_reached`). An amount rather than a fraction: the day's
loss is a difference of two P&L figures, so the capital the kill switch
needs cancels out. Once the P&L is at or below baseline − limit, Submits
that would open or add are refused for the rest of the UTC day
(`RiskRejection::DailyLoss`, metric code `daily_loss`, counter
`tradebot_daily_loss_total`, alert `DailyLossLimitHit`); reduce-only
orders, sales of a long and covers of a short pass, and orders already
working keep working; a sale bigger than the long (a flip on a perp) is
an opening order. Not a stop: the strategy keeps running and hears
each refusal through `on_rejected`. With `daily_loss_flatten` the engine
also closes everything as the kill switch does (`close_instrument`),
once per tripped day. The day is UTC, crypto's convention; a US stock's
regular session falls inside one. The day's mark (`engine::DayMark`: day,
baseline, tripped) rides in each `Snapshot`; `run` saves it in the books'
strategy state table under `engine:daily_loss` when it changes and hands
it back as `EngineConfig::daily_resume`, taken only for the same UTC day:
a restart in the middle of a day keeps the day's baseline instead of
forgetting the losses before it (the P&L is the books', so the mark
belongs with them; in-memory paper books start flat and so does the day).

**Stale-data guard.** `[engine] stale_after_bars` (backtests
`--stale-after-bars`, off by default) refuses Submits that would open or
add on an instrument whose newest bar is more than that many of its own
bars older than the event being decided on (`risk::is_stale`; no bar yet
is stale; code `stale`). In an event-driven loop a strategy decides on its
own bar's event, where that bar is never stale, so what the guard catches
is a decision about another instrument (a multi-coin strategy trading a
coin whose feed stopped: halted, dropped subscription, closed market) or
on a non-bar event (an indicator, a funding payment) after the bars
stopped. It is judged by event time, never the wall clock, so a backtest
refuses exactly what a live run does; a bar that reaches the bot late by
the clock is the feed's stall check (`ws::stale_after`), not this. It
overlaps partly with what exists: `rebalance::completes` already makes
multi-coin strategies wait for every coin's bar of the same close time,
but skips a halted, delisted or closed coin, and single-coin rules and
on-event decisions have no such wait; halts (`TradingStatus`) refuse
orders outright. The guard is the engine-level backstop for every
strategy. Bars of the same close time still to come (the feed delivers
instruments one by one) are one interval old: at least 1 bar never refuses
them.

**Exposure budget.** An optional per-bot limit (`[limits]
max_exposure`, backtests `--max-exposure`), checked in `engine::risk` so a
backtest refuses exactly what a live run refuses. Exposure is what is at
stake in the quote (`exchange::exposure`): each whitelisted position as
|`Instrument::notional`(qty, last close)| (a perp short counts like a long;
without a close yet, |cost basis|), plus what every working or cancelling
order could add if it filled whole (valued at the last close, a
quote-budget buy at its budget). A Submit that would add past the budget
is refused (the strategy hears `on_rejected`, the report records it);
exactly at the budget is allowed, and an order that adds nothing (a sale,
a cover, anything reduce-only) always passes, so a bot over its budget
after a rally can still get out. Refused rather than clipped: a clipped
order is one the strategy didn't decide, possibly under the venue's
minimum. A partly filled working order is counted whole (errs toward
refusing). Orders accepted earlier on the same event (a rebalance's
several buys) count too: the context's working orders are as of the
event's settle, so the engine adds what each accepted order may add
(`Run::routed`) until the next one.

**Correlated groups.** `[limits.groups.<name>]` (backtests `--group`)
puts a budget on a set of instruments that move together: three large
caps are one bet when the market falls, which a bot-wide budget can't
tell from a spread book. Same valuation summed over the group, gross (a
long and a short inside it add up: a hedge inside a group is still
counted whole, too strict rather than too loose), checked after the
bot-wide budget on every Submit on one of its instruments; an instrument
may sit in several groups and each is checked (`risk::check_group_exposure`,
`RiskRejection::OverGroupExposure { group }`). The metric code is one,
`group_exposure`: names are config-bounded, but alert rules key on codes,
and the name is in the refusal and its log line.

**Account cap.** `[limits] account_max` is the same idea one level up:
the most a venue account may hold, whoever placed the trades (other bots on
the same key, the app). Only a broker can see the account, so it is
checked there, at submit, beside the open-order caps
(`exchange::account_cap::AccountCap`); local paper runs have no account and
refuse the setting. Before an order that could open or grow a position the
broker values the account's holdings at its last closes (a coin with no
whitelisted pair in the run's quote counts 0, warned once per asset:
refusing would block every order for good over fee dust), adds what every
other order open on the account could add, what its own working orders
could add and the order itself, and refuses past the cap with an order
rejection. Other orders (`exchange::account_cap::VenueOrder`, the same
read: anyone's, minus the bot's own matched by venue or client order id)
count what they could add if filled whole, by the rules its own follow: a
spot order what it would bring in (a buy its base, a sell its quote at its
own price; the cap's quote is cash; an asset without a whitelisted pair
counts 0 like a holding), a futures order how much it grows |position|
against the account's position there (another symbol in the run's quote
at its own price × quantity), stops whole, reduce-only nothing. So an
order counts once it is on the venue, not only once filled. The account is
read again when the last read is older than 5 s (`ACCOUNT_CAP_MAX_AGE`):
Binance spot `/api/v3/account` 20 + `/api/v3/openOrders` without a symbol
80 = 100 of the 4 800 weight a minute budgeted, 25% at 12 reads a minute,
only while opening orders keep coming (per-symbol lists would be cheaper
but miss a pair outside the whitelist whose asset the cap prices: an
ETHBTC sell brings BTC; a pair outside the whitelist has its assets read
once from `exchangeInfo`); USDⓈ-M positionRisk + `openOrders` +
`openAlgoOrders`; OKX balance + `orders-pending` + `orders-algo-pending`
(conditional, oco, trigger; ≤ 10 pages of 100, more refuses); eToro one
portfolio read (`orders`, `ordersForOpen`). A failed read refuses
opening orders (fail closed, warned once per streak); a stale read is
never used.

An account read shows an order only once it fills, so two bots that check
at the same moment would each miss the other's order. Each passing order
therefore leaves a reservation (what it could add, valued as the check
valued it), and the bots of one machine on one account (same key values,
network and venue, hashed into `data/locks/account-<hash>/`: no key on
disk) share them (`exchange::account_share::AccountShare`). The check reads
the other bots' reservations and writes its own under one OS file lock
(`guard.lock`, held for file work only, never across a venue request), so
the second bot sees the first's order before it decides; the account read
itself stays outside the lock. Which reservations count is a timing rule,
not a guess: one counts while its order works, and after the order ends
(filled, cancelled, refused) until an account read *sent* at least 2 s
(`SETTLE_MARGIN`) after the end, which holds whatever filled. A read sent
earlier may predate the fill, so the reservation stands in for it; a fill
can be counted twice for a few seconds (in the read and as a reservation),
too strict and never too loose. A bot's own working orders are valued from
its broker's list, so only its ended reservations count for itself, which
also closes the gap where its own order filled after the last read and
left the working list before the next. Brokers bring the reservations up
to date at the end of each settle, so the others see an order end at once.
Liveness is an OS lock each bot holds on its own `<owner>.live` file for
the whole run, dropped by the system however the process ends (no process
id trusted alone: ids are reused, locks are not); a dead bot's working
reservations are marked ended when another finds it gone and age out the
same way, and its files go 10 minutes later. An unreadable file of a live
bot refuses opening orders (fail closed). Reservations in another quote
can't be summed and are skipped (warned once). A reservation whose order
the account read already shows open (its client order id, or the venue
id the owner noted once placed: eToro has no client ids) is counted
there, not again. Without more, bots on different machines see each
other only through the venue: an order counts for the other once it shows
in the other's account read, so both can still overshoot by one order when
they decide within one read's age (≤ 5 s) of each other.

The store is a trait (`exchange::account_share::ReservationStore`):
`FileStore` is the folder above; with `[limits] share_url` it is
`exchange::share_redis::RedisStore`, a Redis every machine reaches. The
cap does the counting either way (one rule, one code path, tested through
an in-memory store); a store only hands the others' reservations to the
check under its lock and writes the new list. Redis layout: one hash per
account (`tradebot:share:{<account hash>}:res`, field = owner, value = the
same JSON as a file, amounts as decimal strings; the hash tag keeps a
Cluster on one slot), a heartbeat key per bot (15 s expiry, renewed every
5 s from a task) in place of the file lock, and a lock key. Redis's Lua
numbers are doubles (exact only to 2^53), so the sum is not done in a
script: the bot takes the lock with `SET NX PX` and a random token (a 10 s
lease), reads every owner and heartbeat, sums in `Decimal`, and writes
through one script that applies the write only if the lock still holds
its token, then releases it. Only string compares happen in Lua; a lease
that ran out meanwhile makes the write a no-op and the order is refused.
Writes that only end our reservations need no lock (a reader that missed
one counted more). A bot whose heartbeat expired is dead: its working
reservations are marked ended (written back only if its heartbeat is still
missing at that instant) and age out by the same rule. Reservations are
stamped with Redis's clock (`TIME`, re-measured at each heartbeat), so
machine clocks don't stretch the 2 s margin. Plain `redis://` only to a
loopback host, else `rediss://`: the amounts aren't secret, but anyone on
the path of a plain connection could answer a read with no reservations
(bots overshoot) or with fake ones (bots refuse everything), and the
password would cross in clear. The password comes from an env var only.
Redis unreachable, a timeout (2 s per command), the lock busy past 3 s or
a lost lease → opening orders refused (`SHARE_FAILED`, warned once per
streak). One sub-account per bot, each funded with its share, stays the
strongest guarantee: the venue enforces it.
What each broker reads: Binance spot and Binance.US every coin balance
(`/api/v3/account`), OKX every currency's `cashBal`
(`/api/v5/account/balance`), Binance USDⓈ-M every open position
(`/fapi/v3/positionRisk`: a whitelisted symbol at our last close, another
at the venue's own `notional` when margined in the run's quote, perps by
|notional| either side), eToro the portfolio (pnl read: units signed by
side on universe instruments; other instruments count 0, no price for
them). Checked against a real server 2026-12-29
(Redis 8.12.2 on loopback, plain `redis://`, no password: ignored test
`live_two_owners_share_reservations` with `TRADEBOT_TEST_REDIS_URL`);
TLS and password paths are not yet exercised on a real server.

**Halts.** A venue can also stop trading a coin with no schedule (a
suspension, a break) and resume later. `MarketEvent::TradingStatus` reports
it; while a coin is halted no order is sent on it (risk and the paper
broker refuse), what is held stays held, and multi-coin strategies neither
wait for its candles nor trade or pick it; when it trades again everything
picks up. A backtest has no status feed: a long gap is cut as a delisting
with no notice, the conservative reading.

**Errors.** A risk refusal, or a venue refusing *one order* (paper refusals,
an unknown order, Binance `-1013` filter failure, `-2010` order rejected,
`-2011` cancel rejected), is recorded in the run report and the run
continues. Every other broker error stops the run: bad keys (`-2015`), clock
skew, rate limits, decode failures, and transport errors, where a submit may
have reached the venue and its state is unknown. A run that kept going
through those would look healthy while trading nothing.

A strategy can also stop the run: `Strategy::fault` reports a defect it
found in itself, such as a script that raised an error or ran past its
budget. The engine checks it after every hook call, before routing, so
nothing the failing call queued reaches the broker, and the run stops with
`StrategyFault`. A live run then closes out as on any error.

Checked by `backtest::check_lookahead`, which any strategy can be put
through (each built-in is, in `crates/backtest/tests/lookahead.rs`): for
every cut point *t*, all candles after *t* are rewritten, and every
decision (each order accepted, each signal refused) and every fill up to
*t*'s close must be identical. Decisions are compared, not just fills: a
strategy peeking one bar ahead changes an order decided at *t* that fills
after *t*, which a fills-only comparison would never see. A strategy that
never trades passes vacuously, and the check says so.

## Providers, feeds and brokers

```rust
trait Provider {
    fn id(&self) -> &str;
    fn asset_classes(&self) -> &[AssetClass];       // the engine refuses mismatches up front
    async fn market_data(&self) -> Result<Box<dyn MarketData>>;
    async fn broker(&self) -> Result<Box<dyn Broker>>;
    async fn resolve(&self, q: &InstrumentQuery) -> Result<Vec<Instrument>>;
}
trait MarketData { async fn next(&mut self) -> Result<Option<MarketEvent>>; }
trait Broker {
    async fn submit(&mut self, o: Order) -> Result<OrderId>;
    async fn cancel(&mut self, id: OrderId) -> Result<()>;
    async fn settle(&mut self, e: &MarketEvent) -> Result<Vec<Fill>>;
    fn position(&self, i: &InstrumentId) -> Position;
    fn open_orders(&self) -> Vec<Order>;
    fn cancelling_orders(&self) -> Vec<Order>;  // cancelled, may still fill; default none
}
```

| | Backtest | Live |
|---|---|---|
| Provider | `BacktestProvider` | `BinanceSpotProvider` (also `UsdmProvider`, `EtoroProvider`; paper on live prices: `UsdmPaperProvider`, `MaxPaperProvider`) |
| Feed | Cached klines, merged across instruments by (close time, id); the last `history_len` bars before the start replayed first as `Backfill` | `KlineStream`: Binance WebSocket, closed bars only; warms up with the last `history_len` bars as `Backfill` |
| Broker | `PaperBroker` with a pluggable `FillModel`, `SlippageModel`, `FeeModel` | `BinanceBroker` over signed REST |

Both warm up the same way, so a backtest's first decision sees the
history a live run's would: without it, a strategy needing N bars sat out
the first N bars of every backtest, in cash, which flattered it in a
falling market and handicapped it in a rising one. The report starts at
the backtest's start; warm-up bars are no part of it.

A backtest learns of a delisting when a live run would have, never from
where its data ends: that would sell a coin before a halt nobody had
announced. Announced delistings come from a committed reference file with
their sources and replay at the announcement. A series that stops (a gap
longer than `--max-gap-hours`, or an early end) is cut and delisted on the
spot with no notice, so its holding stays at its last price; this also
keeps a reused symbol (LUNAUSDT after LUNA's collapse) from splicing two
coins. The paper broker then does what the venue does: cancels the coin's
orders and refuses new ones.

The paper broker and the Binance broker refuse the same things before
submitting (unknown instrument, reused id, selling more than the holding
minus pending sells), so a strategy sees identical refusals in both.

## Backtest fill model

A candle carries four prices and can't say whether its high or its low came
first. `NextOpenFillModel`, the default, settles that ambiguity the same way
every time:

- An order is evaluated only on candles that open after it was created.
- **Market:** fills at the next candle's open, as a taker.
- **Limit buy:** on its first candle, if the open is strictly below the
  limit, fills at the open as a taker. Otherwise it rests, and fills at the
  limit as a maker only if price trades *through* it (`low < limit`).
  Touching exactly the limit doesn't fill, because queue position is
  unknown. Sells mirror this. IOC/FOK: the first open, or expire. No partial
  fills.
- **Stop:** triggers at `high >= stop` (buy) or `low <= stop` (sell).
  Stop-market fills at the stop, or at the open if price gapped through.
  Stop-limit never fills on its trigger candle (the worse case), and from
  the next candle on behaves as a limit.
- **Quote-budget market buy** (Binance `quoteOrderQty`): sized at the
  slipped fill price to the largest lot multiple whose notional plus quote
  fee fits the budget. It never spends more than the budget.
- **Fees** apply to every fill, in the received asset like Binance, or in
  quote. **Slippage** (in bps) applies to taker fills only, rounded to the
  tick against the trader, and is capped at the limit for a limit order.
- If a stop and a target fall in one candle, the model can't know which came
  first, and it assumes the worse.

The paper broker refuses sells beyond the holding minus pending sells, and
an order that would pass the instrument's open-order caps (Binance
`MAX_NUM_ORDERS`, 200 on BTCUSDT counting stops, and `MAX_NUM_ALGO_ORDERS`,
5 stops); the Binance broker refuses the same before sending. In
a backtest it also trades from the initial cash and refuses, at submit, a
buy it can't cover, as Binance does. Each pending buy reserves the most it
can spend (its quote budget, its notional at the limit, or a market buy's
notional at the last close plus slippage). A pending market sell's
expected proceeds count as available: live, a market sell fills at once,
so a buy placed right after it can spend them, and rotating strategies
rely on that. A sell is never refused for lack of quote. When a buy
fills, its actual cost is checked against actual cash, counting no sale
that hasn't filled yet. A backtest replays one coin's candle at a time, so
at one open a rotation's buy can come due before the sale funding it (its
coin sorts first); it then waits for the market sells filling at that
same open, and fills after them at its own candle's price, as live, where
the sale goes first. If it still doesn't fit (the sale raised less, or
was cancelled) it is dropped unfilled, as Binance would refuse it
(`-2010`), so cash never goes negative. `VolumeFillModel` wraps either
model and lets an order fill only on a bar where it is at most a share of
the volume traded (`backtest --max-volume-share`). It never fills part of
an order: a bigger order waits for a bar that can take it, a stop that
triggers on a thin bar stays triggered and fills at the next open with
enough volume, and an IOC expires. It has no market-impact cost, so it
shows delay, not the worse price a real order walking the book would get.
The engine and strategies never see which model is in use.

eToro backtests use `TouchFillModel` instead, because eToro has no
resting limit order: a limit buy is a market-if-touched order, which
executes at market once the price touches it. So a touch (`low <= limit`)
fills, at the limit as a taker, with slippage *not* capped at the limit.
IOC limits and stops are refused at submit (`FillModel::accepts`), as the
eToro broker refuses them, so a backtest can't use what live can't.

## Backtest report

All figures are exact decimals:

- **Equity** is cash plus holdings at the latest close, once per close time.
  The report keeps its own cash ledger by replaying fills.
- **Maximum drawdown** is a fraction of the running peak, which starts at
  the initial cash.
- **`min_cash`** is the lowest cash after the fills of any one instant.
  Fills with the same timestamp (several coins at one open) are
  simultaneous and count together, so the order the backtest replays
  coins in can't decide the figure. The report's ledger is
  independent of the broker's balance, so a negative value would expose a
  broker that let an overspend through.
- **A closed trade** is a sell, and it counts as a win if its realized P&L
  is positive.
- **Sharpe** is the mean over the sample standard deviation of per-bar
  equity returns, times √(bars per year), counted from the equity curve's own bars over its span (24/7 markets: 8760 at 1h; daily stocks, closed weekends and holidays: about 252), with a
  zero risk-free rate. It is `None` with fewer than two returns or zero
  deviation. `Report::with_risk_free` (CLI `--risk-free tbill_3m`, any
  cached rate series in percent) adds Sharpe of the returns less the rate
  in force at each step's start, for the step's length. The report is not a
  decision, so the day's own rate is used, with no publication delay.
- **Cash interest** (`Report::compute_with_cash`, provider
  `with_cash_interest`, CLI `--cash-interest <rate> [--cash-share r]`,
  spot only): between two close times the ledger's positive cash outside
  Simple Earn earns the rate in force at the earlier one × share, simple,
  added to equity, never spent. Neither broker nor strategy sees it (a
  strategy sizes from its books, live too). It is an assumption: the rate
  a broker pays isn't measured.
- **CAGR** is (last / first equity point)^(1 / years) − 1 over the curve's
  span in 365.25-day years; none under 90 days (`MIN_CAGR_DAYS`: a
  shorter run's exponent turns noise into a headline), −100% if equity
  ended at or below zero. **Calmar** is CAGR over max drawdown (none at
  drawdown 0). Both take a root (`exp(ln x / years)`): display only.
- **Longest drawdown** is the longest stretch, in days, from a running
  peak (starting at the initial cash) until equity is back at or above
  it, or to the end of the run if it never is.
- **Profit factor** is the realized gains of closed trades over their
  realized losses (none without a loss); **expectancy** is mean realized
  P&L per closed trade (fees included in each). A perp's closing fill
  counts, as for the win rate.
- **Turnover** is the notional of every fill, both sides, over the mean
  of the equity curve, per 365.25-day year of its span.
- **Sortino** is the same ratio over the downside deviation √(Σ min(r, 0)² /
  n), so gains don't count as risk. **Time in market** is the share of
  equity steps that ended holding a position worth at least the minimum
  notional (dust counts as cash). **Fees paid** sums every fee in quote:
  base fees at the fill price, third-asset fees at their given value.
  Slippage isn't included, because it is already inside the fill prices.

Beyond the report, `crates/cli/src/stats.rs` computes statistics about
how far a result could be luck, for `backtest` and the console, in `f64`
(display only, like the DSR below):

- **Bootstrap ranges** (`--bootstrap N`): a stationary block bootstrap
  (Politis & Romano, "The Stationary Bootstrap", JASA 89(428), 1994) of
  the per-step equity returns. Each resample is as long as the run: the
  first index uniform, each next one a fresh uniform start with
  probability p = 1/L, else the following index (circular), so blocks
  have geometric lengths of mean L = ⌈√n⌉. Total return (compounded),
  Sharpe (annualized as the report's) and max drawdown (peak from the
  path's start) are recomputed per resample; the range is the 5th and
  95th percentile by nearest rank (⌈q·m⌉-th smallest, no
  interpolation), a resample without dispersion left out of the Sharpe's.
  Against `--benchmark`, steps between shared close times are resampled as
  pairs and each statistic is strategy − benchmark. SplitMix64 with seed
  1: reruns print the same.
- **PSR and minimum track record** (always): from the per-step returns'
  Sharpe SR, skew γ₃ and Pearson kurtosis γ₄ (`dsr::Moments`),
  PSR(SR*) = Φ((SR − SR*)·√(n − 1) / √(1 − γ₃·SR + (γ₄ − 1)/4·SR²)) with
  SR* = 0, and MinTRL = 1 + (1 − γ₃·SR + (γ₄ − 1)/4·SR²)·(Φ⁻¹(0.95) /
  (SR − SR*))² returns (Bailey & López de Prado, "The Sharpe Ratio
  Efficient Frontier", Journal of Risk 15(2), 2012), in calendar days at
  the curve's mean step; none at SR ≤ 0. Per-step SR: annualizing scales
  SR and √n alike. Independent returns assumed.
- **Cost sweep** (`--cost-sweep`, `crates/cli/src/cost_sweep.rs`): every
  cost × k (`BacktestArgs::cost_scale`: `--fee` or each venue fee rule
  via `FeeRule::scaled`, slippage at every session, the hedge's futures
  fee; not the liquidation clearance) for strategy and benchmark alike;
  edge(k) = strategy − benchmark total return (exact decimals) at k ∈
  {0, 0.5, 1, 2}, then six halvings of the first bracket where it turns
  ≤ 0 (assumes it falls with cost; the first crossing is reported).
- **Regimes** (`--regimes`): each equity step [t₀, t₁] is labelled by an
  asset's (benchmark, else first symbol) trailing return c(t₀) /
  c(t₀ − 200 d) − 1, c(t) = newest cached close at or before t (closes
  before `--from` included; none that far back → unknown): > +10% bull,
  < −10% bear, else sideways. Per regime: share of time (step durations),
  the strategy's step returns compounded, and holding's c(t₁)/c(t₀)
  compounded over the same steps (no costs). Calendar days, so 200 days
  is ~140 trading days on a stock venue.

Regression tests (`crates/backtest/tests/ratio_hop*.rs`, `sma_trend.rs`)
replay small hand-built fixtures and assert values worked out by hand, so a
refactor can't silently change P&L.

Parameters are tuned walk-forward (`trade-bot sweep`, `crates/cli/src/sweep.rs`):
the range is cut into rolling train/test windows; every combination of a
`[sweep]` grid is backtested on each train window, the best (by Sharpe,
return or return/drawdown) is scored on the following, unseen test window,
and the report sets that pick against the median combination there. Only
test windows count, so a fit to the past shows up as a train → test gap
instead of a headline number.

Each window also carries the pick's deflated Sharpe ratio
(`crates/cli/src/dsr.rs`; Bailey & López de Prado, "The Deflated Sharpe
Ratio", Journal of Portfolio Management 40(5), 2014): Φ((SR − SR₀)·√(T − 1)
/ √(1 − γ₃·SR + (γ₄ − 1)/4·SR²)), with SR₀ = √V·((1 − γ)·Φ⁻¹(1 − 1/N) +
γ·Φ⁻¹(1 − 1/(N·e))) the Sharpe the best of N luck-only trials is expected
to show. N = combinations that ran on the train window, V = sample
variance of their per-bar Sharpes; T, skew γ₃ and Pearson kurtosis γ₄
come from the pick's per-bar returns. Φ is Hart's algorithm (West 2005),
Φ⁻¹ Acklam's with one Halley step; the paper's own example (DSR 0.9004)
is a test. It is computed in `f64`: a statistic printed for a person, not
money and never an input to a decision (invariant 1 is about money). The
grid's combinations are correlated, so N overstates the independent
trials and the DSR errs low.

## Binance

**Networks.** `exchange.network` selects the hosts:

| Network | REST | WebSocket |
|---|---|---|
| `testnet` | `testnet.binance.vision` | `stream.testnet.binance.vision` |
| `demo` | `demo-api.binance.com` | `demo-stream.binance.com` |
| `live` | `api.binance.com` | `stream.binance.com:9443` |

Historical data for backtests comes from the keyless `data-api.binance.vision`.

**Signing.** HMAC-SHA256 over the query string, with the server-time offset
measured at start so a skewed local clock doesn't get every request
rejected. HTTP and the clock sit behind traits (`Transport`, `Clock`), so
tests never touch the network. The signer reproduces the example signature
in Binance's documentation. Every request is bounded by
`exchange.http_timeout_secs`.

**Rate limits.** Binance allows 6000 request weight per IP per minute and
100 orders per 10 seconds (200,000 per day) per account, and bans an IP that
keeps exceeding them. Every REST call first waits in
`exchange::rate_limit::RateLimiter` until it fits 80% of each limit, so other
programs on the IP keep some room. It is a sliding-window log, not a leaky or
token bucket: Binance's windows are fixed, and a bucket holding the whole
budget can spend it just before a window resets and again just after, nearly
twice the limit in one Binance minute; the log keeps every span of the
window within budget. Weights per endpoint (`binance::limits`) were measured
from the `X-MBX-USED-WEIGHT-1M` header; that header, reported on every
response, also corrects the count when it is higher (something else using
the IP). A 429 or 418 holds every request, the exit close-out's included,
for `Retry-After`; the error itself still stops the run. One limiter is
shared by all of a provider's clients, since the weight is counted per IP.

**Startup checks.** A read-only signed `GET /api/v3/account` must succeed
and report `canTrade` before any order is placed.

**Orders.** A client order id is a per-run tag plus the engine's id
(`tb<start time in base 36>-o-N`). Engine ids restart at `o-1` each run, and
Binance keeps client ids unique only among open orders, so the tag keeps
them unique across runs and marks the bot's own orders. After submit, status
and cancel go by Binance's `orderId` from the submit reply, never by client
id. A quote budget is sent as `quoteOrderQty`, rounded toward zero.

**Feed.** The kline WebSocket runs inside `feed::ReconnectingFeed`. On first
connect it fetches the last `history_len` closed bars per coin over REST as
`MarketEvent::Backfill`, so indicators start full after a restart. When the
socket drops or stalls it reconnects with backoff (1 s doubling to 60 s) for
up to `exchange.max_outage_secs`, then backfills the bars it missed: all but
the newest per coin as `Backfill` (history only, since deciding on them
would trade on stale prices), the newest as `Candle`. It subscribes before
backfilling so nothing closes unseen in between, and drops bars it already
emitted. Missed bars are merged by (close time, instrument), as the backtest
orders them.

A venue refusing *one pair's* subscription mid-run (OKX and Bybit, when
a pair is delisted or renamed) halts that pair, not the feed: the stream
reports `TradingStatus { trading: false }` for it and keeps streaming the
others, and `ReconnectingFeed` warns once, stamps the halt no earlier
than the newest bar it delivered (or with the next bar's time if none
yet), and leaves the pair out of REST backfills, which the venue can't
serve either. Every reconnect subscribes it again; its first live bar is
preceded by `trading: true`. A healthy connection doesn't retry it: a
refusal means the pair is gone, and staying halted is the safe reading.
Every pair refused is still a feed error. `StatusWatch` folds the
feed's halts with its own polls, so the engine sees one answer: a pair is
halted while either says so (a poll calling a pair trading doesn't
resume one with no bars).

**Fills.** `settle` polls each open or cancelling order's status and its
`myTrades`. An order is dropped only when Binance reports it closed *and* its
trades add up to `executedQty`, since the two endpoints can lag each other.
Fills are polled once per candle, the same timing as the paper broker.

**Which orders are polled.** Polling every open order each event costs two
signed requests per order per event: a 20-level grid at 1s bars spends
most of the weight budget re-reading orders that haven't changed. So the
broker also holds a user data stream (`binance::user_stream`): one
WebSocket API connection, subscribed with `userDataStream.subscribe.signature`
(the listenKey stream is gone, HTTP 410 since 2026), on which Binance pushes
an `executionReport` for every order change. The stream only names the
orders that changed. Their status and trades are still read over REST, so
fills have one code path. An order is polled at a settle if the stream
named it, it was submitted or cancelled since the last settle, or its
trades lagged its status at the last poll. Every order is polled before the
first subscription, after every reconnect (events in the gap are lost),
while the stream is down, after an unreadable message, and once a minute
regardless. A stream that never connects leaves the old behaviour: every
order, every event. There's no key to keep alive: a signature subscription
lasts as long as its connection, and Binance ends connections at 24 hours
and announces maintenance with a `serverShutdown` event. The bot renews
ahead of both, with a new connection at 23 hours or on that event, without
backoff, followed by the usual full poll. Stream failure is a warning, never a stop. It's off
with `exchange.user_stream = false`, and while `rest_url` is overridden,
since it would watch the network's real host, not the override's orders.

**BNB fees.** A fee in a third asset is valued at the `close` of the
one-minute `{asset}{quote}` kline (e.g. BNBUSDT) containing the trade,
using that pair's `Instrument::notional`. REST klines include the minute
in progress, so a fee valued during its minute (usual when live) gets the
latest price then; one valued after (restart reconcile) gets the final
close. `myTrades` doesn't report
Binance's own rate, so this is an approximation of at most a minute's BNB
price move on a fraction-of-a-percent fee. A missing pair or candle is an
error, never a guess. A fee in a coin the whitelist trades (BNB with
BNBUSDT whitelisted) is an error too: the books' BNB would overstate the
account. Turn off BNB fee burn or drop the BNB pair.

**One coin, one role.** Startup refuses a spot whitelist where an asset is
both a traded coin and another pair's quote (BTCUSDT beside ETHBTC): the
books hold coins, not quote cash, so ETHBTC's trades would move the BTC
balance behind the books' back. Holdings are checked against the account
per asset, summed over every pair of that coin (BTCUSDT + BTCFDUSD draw on
one BTC balance).

## Perpetual futures

Binance USDⓈ-M, venue `binance-usdm`, linear contracts, one-way mode;
crypto (`PERPETUAL`) and Binance's stock, ETF and commodity contracts
(`TRADIFI_PERPETUAL`, e.g. SPYUSDT) alike. Perpetuals break the
"owned inventory" assumption, so they change the position model rather
than adding an asset class beside it:

- **Positions** are signed: basis = signed entry notional, a fill against
  the position closes first (realized = closed · (price − entry) · sign)
  and flips with the rest. Fees (quote only) and funding go to realized.
- **Funding** arrives as `MarketEvent::Funding { rate, mark }`; longs pay
  qty · mark · rate when the rate is positive. Live, the amount comes from
  Binance's income history, recorded once per transaction id.
- **Margin** (`core::margin`): leverage brackets, initial and maintenance
  margin, unrealized P&L, and the liquidation price by Binance's published
  formula, pinned to its worked example.
- **`PerpPaperBroker`**: the spot fill model, with fills moving margin
  rather than cash (isolated or cross). It refuses leverage above the
  bracket and orders the wallet can't margin, and liquidates at the
  liquidation price when the mark-price bar (else the trade bar) crosses
  it, charging the clearance fee up to the margin left.
- **Backtest** replays cached funding and mark-price bars; the report
  books realized P&L and funding as cash and values open positions at
  qty · close − basis.
- **Live** (`UsdmBroker`, `[perp] fills = "venue"`): checks one-way mode
  and single-asset margin (Multi-Assets mode refused: the margin model
  holds the quote asset only),
  sets each symbol's margin type and leverage at start (`[perp]`, or its
  `[perp.symbols.<SYM>]` entry), stops through the algo-order
  service, and compares its books with Binance's position on every bar,
  stopping the run if they disagree and nothing of ours explains it.
  Real money passes the same three locks as spot. The venue liquidates.

### Hedges

A backtest can trade spot and perpetuals together
(`BacktestProvider::with_hedge`): a routing broker sends each order to a
spot paper broker or a perpetual one by instrument, each with its own
wallet and fees, as Binance keeps the spot and futures wallets apart. The
report values both in one ledger and starts from both wallets. Money moves
between them only on a `Signal::Transfer` (spot cash up to what pending
buys leave free; futures wallet up to what no margin needs, unrealized
profit excluded), so the report's equity never moves on one.
`funding_carry` with `transfer = true` uses it: before each entry it splits
its total cash so both legs reach the same notional, undoing the rally
exits that leave the short's loss in the futures wallet and the gain in
the spot one. Live runs trade one venue, so hedges are backtest only.

## eToro

eToro is a broker, not an exchange: an order opens or closes *positions*,
and there is no order book. The bot buys only the real asset (long, 1x,
USD-priced), which makes it `AssetClass::Spot`. eToro publishes no tick or
unit step: the bot uses 1e-8 for prices and 1e-6 for units, the precision
every position eToro opened carried.

| Strategy asks for | eToro does |
|---|---|
| market buy (base or quote budget) | open a position at market |
| limit buy below the market | market-if-touched order, waits until touched |
| limit buy at or above the market | market (eToro's MIT above the market waits for a rise, like a stop) |
| market sell | close the oldest positions; a partial close only within eToro's rules (≥ minimum deducted, ≥ $1 left, else whole close or refusal) |
| limit sell above the market | take-profit on whole positions summing to the quantity |
| IOC limit, stops | refused (eToro's IOC ignored its limit on demo) |

Fills are polled over REST. Close fees come from eToro's private
WebSocket, the only place it reports them. A triggered MIT runs under a
new order id, so its fill is found through the position it opened. Bars
are polled over REST (eToro's candle channel is refused). The recent-bars
endpoint stamps a daily bar 00:00 UTC of the day it ends while the history
endpoint behind backtests stamps the same bar (same four prices, checked
on 1000 bars each of four instruments) at its 17:00 New York open:
`etoro::market::daily_open` restamps live bars to the history's time (US
daylight-saving rule) and a label not at midnight is refused on a row that
could be a closed bar (the forming row, dropped anyway, is dropped with a
debug log instead of failing every poll), so a backtest
and a live run see one bar at one time. The same restamp lets
`fetch-data` stand the recent endpoint in for the history one when that
answers 5xx (`EtoroClient::history_or_recent`, daily and hourly only: the
newest 1000 bars, a note saying how far back; `backtest::fetch` refuses a
stand-in that would leave a gap after cached bars (kept only if its
oldest bar overlaps the cache's last or is the very next bar), since gaps inside the
cache are never filled later). A daily bar is taken once past both
its stamped close and 17:00 New York (`closed_by`: across a clock change it
lasts 23 or 25 hours), polled hourly since 17:00 New York is an hour
boundary in UTC. A closed market
is reported as a session (`MarketSession`), not a halt: eToro takes
orders while closed and fills them at the open, where a backtest fills
them too, so strategies keep deciding (a daily stock bar closes after the
market does); multi-coin strategies stop waiting for a closed stock's
bars once they stop coming, so crypto keeps trading overnight. Reconcile at start and exit
cancels waiting orders, clears our take-profits, and refuses to start if
the books and the account hold different units of an instrument. During
the run the same comparison runs once per close time while nothing of
ours is working, and a difference stops the run: a stock split missing
from the split list or a position opened or closed by hand would
otherwise be sold in the wrong amount. Listed splits (`config/splits/
etoro.toml`, built into the binary, plus `[etoro] splits_file`) reach a
run through `exchange::split_watch::SplitWatch` (each just before the
first event at or after it, as the backtest merges them; one older than
the first bar isn't delivered). The broker books each with
`Ledger::record_split`; at start (and exit) reconcile books the listed
splits up to now itself, interleaved by time with the fills it recovers,
so an order that executed before a split while the bot was down is
stored on the old scale before the split rescales the holding (a
recovered fill older than a split the books already hold is refused by
name). The account check accepts books that differ from the account by
exactly a split's ratio within 7 days of it, since eToro adjusts at a
moment of its own. Cash dividends reach a run the
same way through `exchange::dividend_watch::DividendWatch`, wrapped
around the split watch: the committed `config/dividends/etoro.toml`
(ETFs, which eToro lists none of) plus eToro's own list for each stock in
the universe, read hourly. eToro adds a dividend only once its ex-date
has passed, so a run usually learns one after its cut; it is then
delivered before the next event, stamped with the newest time already
delivered (the feed never goes back). Who books it depends on the run:

| Run | Booked by |
|---|---|
| Backtest (`--venue etoro`, `--cfd`, `--venue alpaca`) | `PaperBroker` / `PerpPaperBroker` (position + cash or wallet) and the report's ledger (`Report.dividends`), same `DividendTerms` |
| eToro CFD local paper (`EtoroCfdPaperProvider`) | `PerpPaperBroker` with `[etoro] dividend_tax`, on the position held when the event arrives |
| Alpaca local paper (`AlpacaPaperProvider`) | `PaperBroker` with `[alpaca] dividend_tax`; list = committed `config/dividends/alpaca.toml` only |
| eToro account runs (`EtoroBroker`: real asset or `cfd_fills = "venue"`) | Nobody: the broker ignores the event, the books store no dividend; eToro credits the account, and the account check compares units, not cash |

A long receives `per_unit · qty · (1 − tax)`, a short pays the gross
(`DividendTerms { long_paid, short_charged }`); the engine refreshes the
strategy's position afterwards, as for funding. Persisted paper books
store a booked dividend as a `dividend-<at>` credit row. Backtests read
the same lists: `fetch-data --venue etoro` caches
each stock's under `data/dividends/etoro/`, from 2020 only. eToro states
amounts on today's share count, so each is multiplied back by the splits
after it, and the split list starts in 2020: an older dividend would be
scaled by splits the bot doesn't know (AAPL's 2013 one 7× too small).
This is the eToro
counterpart of the perpetuals' per-bar position check. Real US stocks need a W-8BEN
declared in config. Backtests use `TouchFillModel` (above).

## MAX (MaiCoin)

MAX has no testnet, so the bot never sends it an order: a MAX run is
MAX's live bars plus the local `PaperBroker`, the backtest model on live
prices. Precision is per market, read from MAX's market list as exact
text; MAX's REST bars carry no quote volume, so it is estimated there.

## OKX

`exchange::okx` (venue `okx`, `okx:BTCUSDT` = OKX's `BTC-USDT`) reads
OKX's keyless REST: the instrument list once per client (instId is always
`<base>-<quote>`, so the pair whose currencies spell the symbol is the
one), candles newest first, paged back with `after`, the forming bar
(`confirm` "0") dropped. Every number is a JSON string, parsed exactly.
OKX limits each public endpoint per IP over 2 s (candles 40, history and
instruments 20); one weighted window of 40, the 20-a-window endpoints
weighing 2, keeps any mix under each limit. A run is the backtest model
on OKX's live bars, like MAX: the business WebSocket's closed candles
(`confirm` "1", pushed once per bar, empty bars included) behind
`ReconnectingFeed`, a text `ping` after 20 s of silence (OKX closes a
connection silent for 30 s), and the local `PaperBroker`. OKX refuses
an unknown pair's subscription arg by arg (60018 naming the `instId`);
that pair is halted and the rest stream on (see Feed). No signed
client there. Orders (`okx::{signed, broker, reconcile, provider,
audit}`, route `OkxOrders(network)`, a config without `[paper]`): an
`OkxSignedClient` bound to one environment (demo trading puts
`x-simulated-trading: 1` on every request; production never), signing
timestamp + method + path?query + body (HMAC-SHA256, base64) with key,
passphrase and ISO-ms timestamp headers; `OkxBroker` follows
`BinanceBroker`'s rules (journal before submit, `clOrdId` `tb<tag>o<N>`,
poll order + fills each settle, close only when ended and fills =
`accFillSz`, account check while idle); reconcile and orphans as Binance
(51603 = never placed / forgotten). Stops are algo orders, the way
USDⓈ-M does them: `POST /trade/order-algo` `conditional` with the
stop-loss leg (`slTriggerPx`, `slTriggerPxType` `last`, `slOrdPx` `-1`
or the limit; a market buy says `tgtCcy` `base_ccy`); `trigger` orders
were passed over because they refuse `tgtCcy` (51281), leaving a market
buy's size unit unstated. The journal row holds the `algoId`, and the
client id `tb<tag>S<N>` (an uppercase `S` can't occur in a lowercase run
tag) tells reconcile and audit to read the row as an algo order: settle
reads `/trade/order-algo` until `effective`, then polls the order in
`ordIdList` like any other; cancel goes to `/trade/cancel-algos` until
then (51416 "already triggered" → cancel the placed order). Startup's
orphan scan reads `/trade/orders-algo-pending` too. A demo run reads demo trading's own
candles and filters. Pair state (`okx::status`): each minute
every whitelisted pair's `state` is read afresh
(`/public/instruments?instId=`, weight 2) through the shared
`StatusWatch`; anything but `live` (`suspend`, `preopen`, `test`,
`rebase`, `post_only`: market orders refused there too) is
`TradingStatus { trading: false }`, back to `live` is `true`.

## Bybit

`exchange::bybit` (venue `bybit`, `bybit:BTCUSDT` = Bybit's `BTCUSDT`)
reads Bybit's keyless v5 REST: the spot instrument list once per client
(one reply, no pagination for spot; the symbol is always base + quote),
candles newest first, 1,000 a page, paged back with `end` (inclusive)
under a fixed `start`. REST rows carry no "closed" flag and the newest is
the forming bar: a bar is kept only when its close is before the reply's
`time`, Bybit's clock (a slow or fast local clock can neither drop a
closed bar nor take a forming one). Every number is a JSON string, parsed
exactly. Bybit limits REST per IP, 600 requests per 5 s, any endpoint;
past it, HTTP 403 and a ban of at least 10 minutes, so a 403 holds every
request for 10 minutes. A run is the backtest model on Bybit's live bars,
like OKX: the public spot WebSocket's closed candles (`confirm` true,
about 0.7 s after the bar ends), subscribed ten topics per request (spot's
maximum; one unknown topic refuses its whole request, naming only the
first, so a refused request is sent again one topic per request and a
refused lone topic halts its pair, see Feed), `{"op":"ping"}`
every 20 s, behind `ReconnectingFeed`, with `StatusWatch` asking each pair
by symbol every minute (spot lists only `Trading` pairs, so a missing pair
is halted) and the local `PaperBroker` (fees per pair through a
`FeeTable`). No signed client: no order reaches Bybit.

## Hyperliquid

`exchange::hyperliquid` (venue `hyperliquid`, `hyperliquid:BTC` = coin
`BTC`, class `Perpetual`, quote USDC) reads Hyperliquid's keyless info
endpoint (`POST /info`, JSON body). `metaAndAssetCtxs` gives each coin's
`szDecimals`, `maxLeverage`, margin table and mark price, read once per
client. Tick: 5 significant figures, at most 6 − `szDecimals` decimals, so
it depends on the price; taken from today's mark (`tick_for`). Lot
10^−`szDecimals`, minimum order value $10. Margin tiers map onto
`Brackets`: maintenance rate = 1/(2·max leverage), deduction = Binance's
cum (`cum_n = cum_{n−1} + lower_n·(rate_n − rate_{n−1})`); Hyperliquid's
liquidation price, `price − side·margin/size/(1 − rate·side)`, has the same
root as Binance's formula, so `margin::liquidation_price` serves both;
clearance 0. Candles: `candleSnapshot`, all strings, newest 5,000 per coin
and interval in one reply, forming bar included (dropped by the local
clock, 2 s skew), quote volume estimated v·(o+h+l+c)/4. Funding:
`fundingHistory`, 500 a page, no price (backtest: bar open; paper: oracle
price at poll). Limits 1200 weight/min per IP, info 20 each. The paper run
polls REST rather than the WebSocket: the socket pushes the forming bar on
each trade with no closed flag, and the last push before the boundary
missed the bar's final trade when checked. `HyperliquidFeed` polls 3 s
after each boundary, fills minutes without trades flat at the last close
(volume 0, as Hyperliquid's history) once a later bar or the close is
known, newest bar per coin as `Candle`, older ones `Backfill`; wrapped in
`StatusWatch` (delisted coin = halted) and `FundingWatch`, fills by the
local `PerpPaperBroker`. No signed client: no order reaches Hyperliquid.

Mark price. Hyperliquid liquidates on its mark price (docs, "Liquidations":
"Liquidations use the mark price"), a median of three oracle-, book- and
CEX-based prices updated with the oracle about every 3 s, and serves no
mark history. Backtests therefore check the trade bar's range. Paper runs
sample it: `hyperliquid::mark::MarkSampler` keeps one WebSocket subscribed
to `activeAssetCtx` per coin (pushed ~1 s apart whether or not anything
changed: gaps 0.36 / 1.03 / 1.31 s min / median / max, mark changed on ~1
push in 4, measured 2026-12-26) in a background task, recording each
`markPx` with its local arrival time (pure state: `Marks`). The shared
`usdm_paper::MarkWatch`, outermost on the feed, asks it for each closed
bar's mark bar: the mark as a step function over [open, close] (open = the
sample in force at the open, high / low over it and the samples inside,
close = the last at or before the close), delivered as `MarketEvent::Mark`
just before the trade bar. A bar not watched whole (first sample of the
connection after the open, or a gap over `MAX_GAP` 10 s up to the first
sample after the close) gets none: warning, trade-range fallback, because
a partial mark bar would replace the trade range with fewer prices. Bias:
the sampled range is never wider than the venue's; a mark value shorter
than a push gap is missed, so paper can only be optimistic about a
liquidation. Cost: no REST weight; one connection, one subscription per
coin, a ping every 30 s; silent 90 s → reconnect (1 s doubling to 60 s).
Smoke 2026-12-26 (1m sma_long_short BTC): first bar on its trade range,
the next three each preceded by their mark bar.

## Alpaca

`exchange::alpaca` (venue `alpaca`, `alpaca:AAPL`, class `UsEquity`)
reads Alpaca's REST with a key even for data (`APCA-API-KEY-ID` /
`APCA-API-SECRET-KEY`): assets from the key's account's trading host
(paper or live), bars from `data.alpaca.markets`, always `feed=iex` and
`adjustment=raw`. Raw because an adjusted history is rewritten with later
corporate actions (a lookahead in the price scale) and live bars are raw;
splits and dividends are replayed from `config/splits/alpaca.toml` and
`config/dividends/alpaca.toml` instead, as on eToro. IEX because it is the
free plan's only real-time feed, so paper and backtest share one source.
Prices are JSON numbers, read from their text. A bar's `t` is its open;
day bars open at New York midnight. A run is the backtest model on those
bars: `AlpacaFeed` polls the bars endpoint 35 s after each boundary (an
hour grid for 4h and 1d), not the WebSocket (minute bars only, silent while
the market is closed, one connection on the free plan), behind
`SplitWatch` and `DividendWatch`, with the local `PaperBroker`, which
books each listed dividend (long net of `[alpaca] dividend_tax`, short
gross). The
backtest provider serves `UsEquity` beside `Spot`; T+1 settlement is not
modelled (proceeds spendable at once, as in a margin account). No order
reaches Alpaca; never run against it (no key at hand).

## Data sources

A backtest's bars may come from a data source instead of its venue
(`--source`, `backtest::source`). The venue keeps everything that decides
a fill (instrument filters, fees, fill model, asset class); the source
replaces only the bars. Two seams carry it:

- Fetching: `backtest::fetch` is `fetch_reference` (venue: filters, fee)
  plus `fetch_bars` over any `BarSource` (every `HistorySource` is one;
  `exchange::tiingo::TiingoClient` is only one). `fetch-data --source`
  runs the venue's half with the venue's client and the bars half with the
  source's, into `klines/<source>/<TICKER>-<iv>.jsonl`, ids
  `<source>:<TICKER>`. A reply for another series is refused.
- Reading: `DataDir::with_sourcing(BarSourcing)` maps venue instruments to
  source series; `read_klines` / `load_klines` read the source file and
  `recut` each bar to the venue's id and day (`DayCut::NewYork17` for
  eToro's history bars, `NewYorkMidnight` for Alpaca; trading date = UTC
  date of the source bar's open + 12 h, which lands Tiingo's 00:00 UTC
  stamp and Alpaca's New York midnight on the same day). Everything
  downstream (warm-up, gap cuts, splits, dividends, fill model) sees one
  series of the venue's instrument. Writes never go through a sourced
  `DataDir`.

Why re-cut: the engine decides on a bar's close and fills at the next
open, so a day closing at another hour than the venue's would decide at a
time no run decides. Why raw prices only: adjusted series embed later
corporate actions (lookahead in scale), and the backtest replays splits
and dividends itself, so adjusted bars would double count them.

Runs never take a source (`run` has no flag): a run's fills happen at the
venue's prices, so it reads the venue's feed. The strategy's code path is
the same (invariant 3); the bars differ, which a sourced backtest states
in a warning, and a published result in its `bars` field.


## Books: journal, ledger, holdings

A live broker keeps its books through three storage traits, combined as
`exchange::Books`; `storage::SqlStore` implements all three:

- **`OrderJournal`** (`orders` table). A row is written as `pending` *before*
  the submit request goes out, becomes `open` with Binance's id on the ack,
  and becomes `closed` only after the order's last fill is recorded. A crash
  at any point leaves either a closed row or one worth checking.
- **`Ledger::record_venue_fill`**. One transaction appends the trade and
  folds it into the holding with `Position::apply`, so storage computes the
  position and a caller can't pass one in that has drifted. It is idempotent
  on the venue's trade id (unique per instrument), so replaying Binance's
  trade history never counts a fill twice. MySQL uses `FOR UPDATE`. Each
  trade also keeps its journal order's run-tagged `client_order_id`, so a
  trade can be joined to its `orders` row across runs: the fill's own
  `order_id` is the engine's, which restarts at `o-1` every run. Rows
  recorded before that column existed have none; no exact link exists for
  them, so none is guessed.
- **`HoldingRepository`**. The current position per instrument, a cache of
  the trade log. The broker's positions *are* these holdings, so they
  survive restarts.

Money columns are exact-decimal TEXT, never `DECIMAL`: SeaORM on SQLite
creates `DECIMAL` as `real` and reads it through `f64`. The cost is no SQL
`SUM` or numeric `ORDER BY` on money; aggregation happens in Rust. Reads go
back through the core constructors, so a corrupt row is an error.

Each network has its own database (default `data/<network>.db`), opened with
pending migrations applied and stamped with its network on first use.
Opening it for another network fails, so fake fills never count as real
holdings.

One run per books: `run` takes an operating-system lock on a file beside
the database (`cli::books_lock`) before opening it, so a second run on the
same books (two processes trading one account, each cancelling and
selling what the other placed) is refused at start, naming the holder's
process id. The system frees the lock when the process ends, crash
included, so a restart never meets a stale lock. It covers one machine.

Books apart don't make bots apart: two bots with their own books (config
`name`) trading one symbol of one account would each read the other's
fills as outside trades and sell the other's holding. So a run that sends
orders also locks each whitelisted instrument for its account and network
(`books_lock::acquire_instruments`; the account told apart by a hash of
its keys, never written). A second bot on the same symbol of the same
account is refused at start; another sub-account's keys, another network
or a local paper run are not affected.

## Restarts

A restart should carry on, not start over. Three things make that work:
the books (positions and the order journal) survive in the database; the
feed warms the strategy's history up with the last `history_len` bars as
`Backfill`; and each strategy's own state is saved after every event
(`Strategy::save_state`, written by a background task to `strategy_state`)
and restored at the next start (`restore_state`), checked against the books.
Saved state applies only under the same params (a SHA-256 of the strategy's
name and params). Fills that happened while the bot was down are recovered by
the startup reconcile and delivered to `on_fill` with the first decision
event, so, for example, `ratio_hop` restarted between the legs of a rotation
buys with the proceeds of the sell that filled meanwhile.

Not every fill the strategy missed happens while the bot is down: the exit
close-out books what cancelled orders filled after the last event, and a
settle that fails may have booked some before failing. So each saved state
carries a fills mark, the newest books trade id whose fill had reached the
engine at that event (`Broker::fills_mark`, `exchange::fills_mark`). A
restart resuming that state hands the strategy every trade of its
whitelist stored after the mark, the reconcile's recoveries among them,
each exactly once. A state saved before marks existed falls back to the
reconcile's list.

`backtest::check_restart` checks this for any strategy (each built-in is,
in `crates/backtest/tests/restart.rs`; the console offers it too): the
series runs once uninterrupted, then at each idle cut point the first half
runs, the strategy's last saved state goes to a fresh strategy, and the
rest runs after a warm-up against the same broker. The fills together must
equal the uninterrupted run's. Cuts with an order working are skipped,
since a live restart's reconcile cancels it.

## Paper books on disk

A local paper run (MAX, Binance.US, OKX, Bybit, Alpaca, Hyperliquid,
USDⓈ-M and eToro CFD paper: live prices, the local paper broker) keeps its
books in memory by default, so a restart starts flat with fresh cash.
`[paper] persist = true` keeps them in a database instead:
`data/paper-<venue>[-<name>].db` (or `db.url`), stamped network `paper` so
it is never opened as testnet, demo or live books, locked like any books.

**What has to survive.** Positions come back from the trade log, but the
log can't give back the rest of the broker's state: the spot cash balance,
the futures wallet and each isolated position's margin (adding or removing
margin moves money without a fill; funding on an isolated position goes to
its margin), the last close or mark per instrument (the balance check
prices market orders at it, unrealized P&L marks at it), and the margin
terms an open position was sized under. `PaperBroker::account` /
`PerpPaperBroker::account` export exactly that (`exchange::paper::
PaperAccount`, money as strings) and `restore_account` puts it back into a
fresh broker.

**Not kept: working orders.** A restarted broker has none, as a venue run's
startup reconcile cancels what was left working. The strategy restores
against a broker with no orders, as live; its `restore_state` already has
to cope with that.

**Why the books can't drift.** `exchange::paper_books::WithPaperBooks`
wraps the provider. After every event its broker writes, synchronously and
in one transaction (`storage::PaperAccountRepository::record_paper_step`,
table `paper_account`, migration 9):

- the event's fills, appended to the trade log and folded into the
  holdings by storage itself (`Position::apply`), as a venue run's are;
- realized P&L no fill explains (funding, a dividend) as a credit in the
  `funding` table, and a split in `splits`;
- the account, with the instruments the fills were booked against.

Before committing, storage compares every holding the step touched with
the broker's own position; a difference writes nothing and stops the run.
So the account row, the trade log and the holdings always describe the
same moment. A failed write stops the run, as a venue run's books failure
does: a paper run that keeps going without its record would resume wrong.

**At start**, the broker is restored only if the books hold together: the
trade log, credits and splits replay from flat to the stored holdings
(`audit::check_books`), the saved positions equal those holdings, and the
broker's restore checks the money adds up:

- spot: `balance = initial + transferred + Σ (realized − basis)`;
- margined: `wallet + Σ isolated = initial + transferred + absorbed +
  Σ realized`, `absorbed` being what the venue took over at forced closes
  (an isolated liquidation's shortfall, the insurance fund, negative
  balance protection);

both within 1e-12 (shares of margin and basis are divisions rounded at
Decimal's 28 digits, added in another order on each side). Settings that
would change what the books mean are refused: another `initial_cash` or
quote asset (set it back, or start new books with another `name` or
`db.url`), an open position outside the whitelist, other leverage or
margin mode under an open position. Fee and slippage may change: they
apply to later fills. Terms of a flat symbol may change.

Strategy state is saved and resumed as in a run with orders (params hash,
fills mark): the broker reports the newest trade id it wrote, so a state
saved one event behind the books gets the fills it missed through
`WithFillsMark`.

`crates/backtest/tests/paper_books.rs` pins the property: spot, isolated
and cross perp runs (funding included) stopped at every idle cut and
restarted from their database make exactly the fills, and end with exactly
the account, of a run never stopped, which itself equals a plain backtest.
`trade-bot audit` reads paper books offline: the replay with the saved
instruments, the saved positions against the holdings, the money identity.

## Reconcile

Binance is the source of truth for what happened; the books say which
orders and fills are the bot's. `binance::reconcile` brings them back in
line. It runs in `provider.broker()` before trading, and again however a run
ends.

For every order the journal hasn't closed:

1. Find it on Binance by venue id, or by client id if the submit reply was
   lost. At startup a pending order Binance has never heard of (`-2013`)
   was never placed, and is closed. At exit it is left pending: a submit
   that just timed out may still land, so the next startup looks again.
2. Cancel it if it is still working. Strategy state isn't persisted, so a
   leftover order has no strategy to manage it.
3. Wait until Binance reports it closed with every executed unit visible as
   a trade (10 polls, 500 ms apart). Otherwise stop and say so.
4. Record every trade (idempotently), then close the row.

At startup only, it also:

- Refuses to start if an open order with the bot's prefix is missing from
  this database: the bot ran under another database, and that order's fills
  would never reach these books. Binance can't tell a lost database from a
  second instance still trading under its own, so this is the default;
  `run --cancel-orphans` instead cancels them and starts (`Orphans::Cancel`),
  for when the database is known lost. They are never adopted: the books
  would hold only those orders' fills, not the lost history. Fills they had
  stay in the account, outside the books. Orders other people placed are only
  logged. The books count only the bot's own fills, and at worst such an
  order uses balance a bot order needed, which Binance then refuses with
  `-2010` (a non-fatal rejection).
- Refuses books that hold more of a coin than the account does (free plus
  locked). Less is fine: the account may hold coins the bot never bought.
  The run applies the same rule while it trades: at a candle with nothing
  of ours working and no fill, at most once a minute
  (`ACCOUNT_CHECK_EVERY`, weight 20), it reads the account and stops if
  coins left it outside the bot, instead of finding out at the next sell.

Each failure reconcile exists for (crash before submit, lost reply, fill
read twice, partial fill then restart, cancel/fill race, database failure
after a fill, lost stream, orphan order) is pinned per venue by a named
test in [the fault matrix](fault-matrix.md), with the venues where a case
can't arise and why (eToro has no client-id lookup; paper books no venue).

## Audit

Reconcile checks only what the next trade depends on (open orders, totals).
`trade-bot audit` (`cli::audit`) checks the whole record, read-only: SQLite
opened with `mode=ro`, never migrated unless `--migrate` is passed, never
stamped. Only GETs are sent. Keys come from the environment or, with
`--env-file`, from the service's key file (same rules as `config check`).

- `exchange::audit::check_books` (offline). Through `storage::AuditLog`, it
  replays every trade in insert order (the order the ledger folded them in;
  average cost depends on order) and adds each funding credit. The result is
  compared exactly with each stored holding. It also reports journal rows not
  closed, trades whose order has no journal row, and adopted `venue-…` trades.
- `binance::audit::spot` / `usdm`. Spot compares books, summed per base
  asset, with balance (free + locked; less is fine; a coin that also quotes
  a pair is a note, uncheckable). USDⓈ-M compares books with `positionRisk`
  (must be equal). Then trade history from the oldest stored trade id
  (`fromId`, ≤ 50 pages of 1000). Every stored trade must be there and be the
  same; a third-asset fee is compared by asset and amount, not the books'
  valuation. Every trade of a journaled or adopted order must be stored.
  Others are only counted. Journaled orders older than the oldest stored
  trade (the scan can't reach their trades) without stored trades are
  looked up by `orderId`, at most 200. USDⓈ-M funding is compared with
  `/fapi/v1/income` (`FUNDING_FEE`, and `SPECIAL_FUNDING_FEE` for off-schedule settlements) from the first trade: same amounts,
  nothing on Binance missing from the books (the bot holds its symbols
  alone). Binance keeps about 90 days; older stored payments are a note.
- `etoro::audit::positions`. Books units per position (Σ `open-…-<pos>` −
  Σ `close-…-<pos>`) are compared one by one with the account's real 1x
  positions. Positions opened or closed outside the bot are errors (a
  start books an outside close it finds in the trade history first, so
  the audit then matches). A position whose books and account units
  differ by exactly a split's ratio (either way: the books' stored splits
  plus the run's list), within 7 days of the split, is a note instead,
  the same window the running bot's account check waits through until
  eToro adjusts. Each
  position the books closed whole must be in eToro's trade history with
  the same units (a partial close's rows by `parentPositionId`); a
  differing close price is a note. Close fees can't be checked: eToro's
  history shows `fees` 0 and a `netProfit` without them (20 demo closes,
  2026-12-03), so closes the books booked with fee 0 (feed down) are
  listed as a note.

Findings are `ok` / `note` / `ERROR`; any error → exit 1. Instruments are
fetched from the venue (asset-class math lives in `Instrument`), so even
`--books-only` needs the network. Checked on the demo accounts 2026-12-03:
five Binance spot databases (stored trades matched Binance's history, books ≤
balance), the eToro demo books (positions matched one by one) and a
USDⓈ-M demo run (position, trade and funding history matched). Edited
copies were reported as errors.

## Replay: explaining a decision

The books record what a run did, not why. `trade-bot replay` (`cli::replay`)
rebuilds the why from what is kept: the config (strategy, params,
whitelist, interval), the kline cache and the books, all read-only and
offline.

- **Same loop.** `cli::prepare_backtest` builds the provider exactly as
  `backtest` does (cache, fees, splits, dividends, gap cuts) for the window
  `--window-bars` before `--at` to three bars after, with the usual warm-up
  before it. `backtest::explain::explain` runs `engine::run` on it with the
  strategy wrapped in a recorder that forwards every hook unchanged (like
  `check_lookahead`'s), so the decisions are the strategy's own
  (invariant 3). Per event time it keeps a `Step`: the events, the fills
  settled before the strategy ran, the strategy's view (`Context`: each
  position, working orders, newest indicator values; invariant 5), the
  lines `Strategy::overlay` draws from its history and its panes' levels,
  every routed signal (queued `ctx.submit`s first, then returned ones: the
  engine's order), each accepted order with what risk sized it from (last
  close; a market order's reference = `Instrument::market_price`; a budget's
  units there) and each refusal with its reason as `on_rejected` heard it.
- **From the books.** Positions at the window's first decision are folded
  from the books' trades before it in insert order, splits before the first
  trade at or after them, funding credited (`audit::check_books`'s rules),
  and handed to the spot paper broker through `BacktestProvider::
  with_opening` (`PaperBroker::restore_account`; the cash identity holds
  by construction). Margined accounts start flat only: their wallet and
  isolated margins aren't in the books; the cash becomes the perpetual
  wallet (a hedge: its spot cash). Cash is `--cash` (a venue run) or,
  for paper books, initial cash plus what the folded positions moved.
  Strategy state is fresh: only the latest state is stored.
- **Compared, never hidden.** `explain::compare` matches each replayed
  order to the journal row with the same instrument, side and decision time
  (`created_at` = the event's ts on every broker; eToro's legs of one order,
  `<id>.c<k>` closes and `<id>.t<k>` take-profits, are one row under `<id>`),
  then compares their fills in total (units, average price via `Instrument`,
  fees summed per asset) and says the time
  gap. Paper books have no journal: fills match by instrument, side and
  time. Verdicts: reproduced, differs, only in replay, only in books. Books
  items outside the replay's span aren't compared; an order decided before
  the window that fills inside it is warned about (it isn't carried in).

`replay backtest` runs a backtest's own flags up to three bars after
`--at` (invariant 2: nothing later changes a decision up to then) and
prints the same trace.

## Shutdown

SIGINT (Ctrl-C), SIGTERM (`kill`, `docker stop`, systemd) and SIGHUP (the
terminal closing) all stop trading and run the exit reconcile, which cancels
the bot's open orders. A second signal during that cleanup abandons it and
exits non-zero, so a person can always get the process back; the next
start's reconcile finishes the job. Holdings are kept, not sold.

A crash or `kill -9` can't be handled in-process. The orders stay live until
the next start, so a long-running bot belongs under a supervisor that
restarts it, unless the venue's dead-man's switch covers them.

### Cancel-after (dead-man's switch)

`exchange::cancel_after`: a `Countdown` is a venue timer that cancels
orders `timeout` after the last renewal (`arm(timeout)`, `disarm()`).
`Heartbeat::start` arms it once (a refusal stops the start) and renews it
from its own task every `timeout / 3`. Renewing from the event loop alone
would not do: an hourly strategy has no event for an hour. Renewing from a
free-running task alone would not either: a stuck engine would keep its
orders alive. So the brokers call `Heartbeat::beat` on every `submit` and
`settle`, and the task renews only while the last beat is within
`quiet_limit = stale_after(interval) + max_outage`, the longest a healthy
run goes without an event (the feed calls a socket stalled after two bars
and a minute, then reconnects for up to `max_outage` before the run
stops). Past it the engine is stuck, and the venue is left to cancel. A
dead process takes the task with it; a dead network fails every renewal
(warned once per streak). Dropping the broker, however the run ends,
aborts the task. Close-out cancels the orders itself and then disarms, so
the timer can't cancel an order placed by hand after the bot stopped. If
close-out fails, the timer is left running as the backstop.

A venue cancel is not a new path: `settle` reads the order as cancelled,
records the fills it had, closes the journal row and drops it from
`open_orders`, as for an expiry. A cancel while the bot is down is found by
the next start's reconcile the same way.

| | OKX `POST /api/v5/trade/cancel-all-after` | Binance `POST /fapi/v1/countdownCancelAll` |
|---|---|---|
| Docs read | 2026-12-27 (Trade, "Cancel All After") | 2026-12-27 ("Auto-Cancel All Open Orders") |
| Scope | tag level: orders placed with `tag` = run tag (account level would cancel every bot's and manual order; ≤ 20 live tag timers per sub-account, 51071) | per symbol, every open order on it |
| Timeout | `timeOut` 0 or 10–120 s | `countdownTime` ms, no published bound (500 ms accepted on demo) |
| Cost | 1 request/s per user + tag | IP weight 10 per symbol |
| Stops | untagged, so never covered (nor the order a triggered stop places) | cancelled too (demo DOGEUSDT 2026-12-27: STOP_MARKET, reduce-only STOP_MARKET and TAKE_PROFIT_MARKET algo orders cancelled with the LIMIT) |
| Default | on, 60 s | off (owner keeps stops); `cancel_after_secs` opts in |

Config: `[exchange] cancel_after_secs` (`preflight::cancel_after`, shared by
`run` and `config check`): 10–120 and ≥ 3 × `http_timeout_secs` (one hung
renewal can't use the window), 0 = off; OKX default
max(60, 3 × `http_timeout_secs`); refused on other venues and local paper.


**Supervision.** `trade-bot service install` runs a config as an OS
service (systemd user unit, launchd agent) from the templates in
`deploy/service/`: started at boot or login, restarted after a failure,
each start reconciling first. Keys come from an env file only the user
can read; a live config is installed only with the live flags typed at
install. A run the kill switch stopped exits with code 3, which systemd
does not restart. `service status` and the console read the state back
through the same parsers (`service::query`: `systemctl --user show
--property ...`, `launchctl print gui/<uid>/<label>` plus `ps -o etime=`).

## Observability

The engine and the Binance client record metrics through the `metrics`
facade. Nothing is recorded unless the binary installs a recorder, so
backtests and tests pay nothing and stay deterministic. Labels are bounded
(instruments, sides, endpoint paths, error codes), never order ids or
amounts.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `tradebot_events_total` | counter | | Market events processed |
| `tradebot_last_candle_close_seconds` | gauge | `instrument` | Close time of the latest candle; `time() - x` is the feed's age |
| `tradebot_orders_submitted_total` | counter | `instrument`, `side` | Orders the broker accepted |
| `tradebot_cancels_requested_total` | counter | | Cancels the broker accepted |
| `tradebot_fills_total` | counter | `instrument`, `side`, `liquidity` | Fills |
| `tradebot_signals_rejected_total` | counter | `source` (`risk`/`broker`), `code` | Signals that didn't become orders |
| `tradebot_binance_request_seconds` | histogram | `method`, `path` | REST request time |
| `tradebot_binance_errors_total` | counter | `path`, `code` | Failed REST requests, by Binance code or `http` |
| `tradebot_reconcile_orders_closed_total` | counter | `phase` | Journal orders reconcile closed |
| `tradebot_reconcile_fills_recovered_total` | counter | `phase` | Fills reconcile recorded that the books lacked |
| `tradebot_reconcile_mismatch_total` | counter | `venue`, `kind` | Books and venue apart: `balance`, `position`, `orphan` (run stopped / start refused), `adopted` (USDⓈ-M trade the bot didn't place), `outside_close` (eToro) |
| `tradebot_fill_slippage_bps` | histogram | `venue`, `side`, `kind` (`market`/`stop`) | Each market fill vs the close it was decided on, each stop-market fill vs its stop; bps, positive = worse for the trader |
| `tradebot_assumed_slippage_bps` | gauge | `venue` | `[paper] slippage_bps`, else the strategy's `slippage_bps` param (set at start) |
| `tradebot_order_ack_seconds` | histogram | `venue` | Time `Broker::submit` took to return an accepted order |

Execution metrics live in the engine, which sees the decision close, the
order kind, the submit call and every fill whatever the venue, so paper
runs record the fill model's slippage and live runs the venue's. Tracking
is per accepted market / stop-market order (`Run::tracked`, dropped once
the broker no longer lists it as working or cancelling); a market fill's
figure includes the move from the decision close to the next open, as the
backtest's does. Not measured: limits (they can't fill worse than their
limit) and the time from submit to fill (the engine sees a fill only at
the next event's settle, so it would measure the bar interval). The CLI
exports both histograms as fixed buckets (`telemetry::SLIPPAGE_BUCKETS`,
`ACK_BUCKETS`): the exporter's default rolling summary forgets a fill
within minutes.

Live state beyond counters reaches the outside through
`engine::run_observed`: the same loop as `run`, handing an `Observer` a
`Snapshot` (positions, open orders, last candle per instrument, counts) after
every event. The observer can't change the run and must return quickly;
plain `run` builds no snapshot at all.

`run` exports all of this when `metrics.enabled` is set: a Prometheus
endpoint at `metrics.listen` (default `127.0.0.1:9184`), process metrics
(memory, CPU, open files) sampled every 15 s, and gauges from the observer:
open orders and the last close per instrument always, and position quantity,
cost basis and realized P&L only with `metrics.include_money`. The endpoint
has no authentication, so a non-loopback address needs
`metrics.allow_public`. If the exporter can't start, the run logs a warning
and trades on.

With `api.enabled`, the same observer feeds the read-only HTTP API (`api`
crate) through a `watch` channel, which never makes the engine wait:
`/status` returns the latest snapshot with network, strategy and start time;
`/positions`, `/orders` and `/trades` read the books. There are only `GET`
routes and none that changes anything; later controls are limited to
pausing, cancelling and stopping, never placing orders or loosening the live
gate. Off loopback the API needs `api.allow_public` and a bearer token from
`TRADEBOT_API_TOKEN`, compared in constant time.

Metric values are `f64`, converted at the moment of recording. They are for
display and alerting only and are never read back into a decision or the
books, so invariant 1 still holds where money is decided.

## Dashboard: how the page stays current

`[api] dashboard = true` serves one static page (`crates/api/src/dashboard.html`,
embedded in the binary) at `/`. The page holds no data. Everything it shows
comes from the API routes, and there is no WebSocket anywhere between the
browser and the bot.

```
 engine loop ──Snapshot (after every event)──> RunObserver ──watch──┐
                                (bars ──> api::CandleHistory ──> /candles)
                                                                    │
 quote poller (every 10 s, venue REST) ──Vec<LiveQuote>──watch──────┤
                                                                    ▼
                                                     api::events (SSE, per browser)
                                                                    │  one HTTP response,
                                                                    │  kept open
                                                                    ▼
 browser: fetch("/events") ── reads stream ──> render() ──> tables
          fetch("/trades"), fetch("/orders") ── only when fills / working orders change
```

**Transport: server-sent events (SSE), not WebSocket.** The page sends one
`GET /events`. The server answers `Content-Type: text/event-stream` and
`Cache-Control: no-cache` and never finishes the response. Each update is a
text block, and a blank line ends each block:

```
event: status
data: {"network":"demo","strategy":"sma_trend","started_at":...,"live":{...Snapshot...}}

event: quotes
data: [{"instrument":"etoro:AAPL","bid":"251.10","ask":"251.13","at":1765380000000}]

: (keep-alive comment, every 15 s)
```

SSE fits because the stream goes one way: the bot talks and the page
listens. The API is read-only by design, so the page never has to send
anything back, and a WebSocket's second direction would have no use. SSE
is a plain HTTP response, so the bearer token, proxies and TLS
termination work as for any other route. The cost is the same as a
WebSocket: one open socket per tab and one small task on the server,
nearly free between messages.

The page reads the stream with `fetch` and a stream reader, not the
browser's `EventSource`. `EventSource` cannot send an `Authorization`
header, which would force the token into the URL, where it lands in logs
and history. With `fetch` the token stays in the header.

**What the server sends, and when** (`api::events`):

1. On connect, the `status` event: run info and the latest engine
   `Snapshot` (`null` before the first event).
2. With a quote poller, the `quotes` event at once.
3. Then a `status` event each time the engine publishes a snapshot (after
   every market event: a bar, a funding payment, a session change), and a
   `quotes` event each time the polled quotes change. Quotes travel apart so
   that a quote tick doesn't resend the whole snapshot, strategy state
   included.

Both sources are `tokio::sync::watch` channels. A watch channel holds only
the newest value. The engine calls `send_replace` and never waits for a
reader. A slow browser skips straight to the latest value: no queue
builds up, and no reader can slow trading. The stream ends when the run
drops the snapshot sender. A dropped quote sender only stops the quotes.

**What the browser does** (`listen` and `render` in the page):

- It splits the stream on blank lines and reads each block's `event:`
  and `data:` lines. Comment lines (keep-alives) are skipped.
- On `status` it renders everything: run facts, positions, open orders,
  latest bars and indicators. It keeps this status as `lastStatus`.
- On `quotes` it stores them by instrument and renders `lastStatus` again,
  so only the valuation changes.
- Trades and orders come from the books (`/trades`, `/orders`: db reads).
  They are fetched only when the fill count, rejection count or set of
  working orders changes from the last status, not on every message.
- If the stream fails or ends, the page shows the error and reconnects
  after 1 s, doubling up to 30 s. The first message after a reconnect is
  the whole current state, because each message is a full snapshot (not a
  diff), so nothing is lost.
- On 401 it asks for the token and keeps it in `sessionStorage`, for this
  tab only.

**The chart** (TradingView Lightweight Charts, served by `api::vendor`,
see Console): `api::CandleHistory` keeps the last `engine.history_len`
closed bars per instrument, fed by the run's observer from every
snapshot's `last_candles` (`api::LiveFeed::publish`: record, then
`send_replace`; warm-up and gap backfills each come with a snapshot, so
nothing is missed; a bar already kept is ignored). The page reads
`/candles` once (and when another instrument is picked), then appends the
selected instrument's newest bar from each `status` event: the history is
sent once, then incrementally, never per event. Fills are the books'
latest 500 (`/trades?limit=500`, already re-read only when the fill count
changes), each placed on the bar it happened in; working orders (limit,
stop, stop-limit prices from the snapshot) and the position's average
entry (cost basis / qty) are dashed price lines, redrawn each status. A
split rewrites the engine's history but not the bars kept here (old
scale before it until restart). Display only, like everything on the page.

**The full-window chart** (`/chart`, `api/src/chart.html`, served beside
`/` outside the token layer: it holds no data) is the same live view laid
out like the console's `/chart`: instrument picker over the run's bars
and positions, chart type, crosshair legend, volume, the price lines
above, and a side panel (P&L, positions, working orders, the latest 100
fills; a click scrolls the chart to the fill's bar). Same token flow:
header via `fetch`, `/events` read as a fetch stream.

Its strategy lines come from `/overlays` (behind the token): the API runs
an `api::ChartOverlay`, a function the CLI registers
(`main::chart_overlay`), over the bars `CandleHistory` keeps, each bar from
at most `history_len` kept bars up to it (`strategy::chart_lines`, as in
the console). The function holds a strategy built afresh from the run's
name and params and calls only `overlay` / `overlay_panes`, which by
contract read only the bars passed and the params. Why not the running
strategy: it lives inside the engine loop, and reaching it from the API
would put a second reader on decision state (invariant 5 runs the other
way too: the API sees the engine only through snapshots). A copy built
from the same params gives the same lines because `overlay` is stateless;
a script strategy draws none (default). Lines need their window inside
the kept bars: the oldest kept bars have no value yet. The page asks once
when an instrument is picked and once per new bar of it. The dashboard's
chart on `/` draws the same lines from the same route with the same code
(`api/src/strategy-lines.js`, served at `/strategy-lines.js` outside the
token layer: no data): price lines over the bars, each oscillator in a
110 px pane added under the 440 px chart, names as a legend, values in
the hover line.

**How a position is valued** (in the browser, display only):

- Position (qty, cost basis, realized P&L) comes from the snapshot, which
  holds the broker's positions as of the last event. For Binance and
  eToro runs these are the books. For local paper runs they are in memory,
  or the paper books on disk with `[paper] persist`.
- The mark is the venue's live bid for a long or ask for a short (the side
  the position would close at), when a quote newer than the last closed
  bar is in. Otherwise it is the last bar's close.
- Value = qty × mark. Unrealized = value − cost basis. The page shows
  three totals over the instruments: unrealized, realized (closed trades
  net of fees, plus funding on perps), and total = unrealized + realized. The cost basis includes the entry
  fee. The exit fee is not deducted.
- This arithmetic is JavaScript floating point, so the page shows it with
  "≈". The books keep exact decimals, and nothing on the page is ever read
  back into a decision.

**Why the bot polls the venue for quotes.** Polling happens only between
the bot and the venue, never between the browser and the bot. Without
quotes, the snapshot changes only when an event arrives: on a daily
strategy, the P&L would stand still for a day. The poller
(`cli::quotes`) runs beside the engine in the run's `select!`, not inside
it, so the strategy never sees a quote (no lookahead, no backtest/live
gap). It runs only when the API is on. Its first poll comes one period
after start, so it doesn't race the engine's startup. One poll serves
every open tab, so tabs can't spend the venue's rate limit, and the keys
never go to the browser. A failure keeps the last quotes and warns once
per outage; the page then values at the last bar. Only a change is
published.

| Venue | Quote source | Cost |
|---|---|---|
| eToro | `GET /api/v2/market-data/rates` for the universe (`EtoroProvider::quotes`), eToro's price time as `at` | 1 request / 10 s = 6/min, market data pool (120/min per key) |
| others | none yet: positions marked at the last close | |

A streamed quote (eToro's `instrument:<id>` topic, Binance `bookTicker`)
would be fresher and cost no requests. The REST poll was chosen first
because it reuses a tested client and needs no new socket to keep alive.

**Limits:**

- Plain HTTP/1.1: a browser opens at most 6 connections per host, and each
  dashboard tab holds one open. Around 6 tabs on one bot, the page's
  `/trades` and `/orders` fetches would queue. TLS in front (HTTP/2)
  removes the limit.
- No TLS in the bot. Off loopback, put a TLS proxy in front: the token
  travels in a header.
- Hidden tabs keep their stream. Mobile browsers may close it when the tab
  is suspended; the page reconnects when it wakes.

## The live gate

`cli::gate::decide` is a pure function, tested against every combination of
its inputs:

- Without `--live`: the configured fake-money network only. `mode = "live"`
  or `network = "live"` in config is refused rather than quietly downgraded,
  so the mismatch gets noticed.
- With `--live`: all three of `mode = "live"`, `exchange.network = "live"`
  and `--i-understand` are required, and every missing one is listed.
- A fake-money run refuses `rest_url` / `ws_url` overrides that point at a
  real-money `*.binance.com` host (only the two demo hosts are allowed),
  since an override could otherwise bypass every lock.

## Configuration

`figment` layers built-in defaults, the TOML file (`config/config.toml`,
`--config` or `BOT_CONFIG`), and `BOT_*` environment variables (nested with
`__`) into one typed struct with `deny_unknown_fields`. A typo is an error,
not a silent default. Validation runs on load, so a bad config never
reaches the trading loop. API keys are the exception to the file layer:
they are read only from the environment (`BINANCE_API_KEY` /
`BINANCE_API_SECRET`, `ETORO_PUBLIC_KEY` / `ETORO_PRIVATE_KEY`, or the
variables `exchange.key_env` / `secret_env` name, so several accounts can
run from one environment), and no field exists that could hold one.
`exchange.rate_budget` sets the share of the venue's request limits a
run takes (`exchange::rate_limit::set_headroom`, process-wide, before any
client is built), so runs sharing an IP (Binance) or a key (eToro) can
split it. A static split wastes what an idle bot leaves; `exchange.rate_limit_share`
shares the window instead (`rate_limit::set_share`): limiters labelled
with their venue scope (`RateLimiter::shared_as`: Binance weight per
`rate_scope` and host, orders per hashed key; eToro per hashed key and
pool) also check and append, after their own log admits a request, one
Redis sorted set per scope and limit (`share_redis::RedisWindows`, one
Lua script on Redis's clock: trim, sum the `id:cost` members, admit or
answer the wait). A Retry-After seen by one bot blocks the scope for all.
The local log keeps counting (venue usage headers raise it), so it is
the floor and the fallback: a failed or slow Redis is skipped for 30 s
and requests go by the local log alone, warned once. Not fail-closed: a
rate limit guards against a ban, not against spending money, and
refusing every request while coordination is down would stop exits and
reconciliation; the worst case is a 429, which the bots wait out.
Instruments may be written bare
(`"QQQ"`): whitelist entries take `exchange.venue`, and strategy params
naming a whitelisted symbol are rewritten to its full id at load, so
strategies, books and logs only ever see `venue:SYMBOL`; a symbol on two
venues of one setup must be written in full. `config/config.example.toml` documents
every field, and a test loads it.

## Strategies and how they are loaded

Python can import a `.py` file at runtime. Rust is compiled, so "drop in a
strategy" has several real answers:

| Approach | Recompile host? | Sandboxed | When |
|---|---|---|---|
| Registry (`inventory`) | yes | n/a | v1: strategies in this repo |
| `cdylib` | no | no (no stable ABI) | rarely |
| Rhai script | no | yes | external authors, candle frequency |
| Lua script | no | yes | external authors who know Lua, candle frequency |
| WASM (`wasmtime`) | no | yes | external authors who need speed |

v1 uses the registry: a strategy file calls `inventory::submit!` and is
available by name, with no central list. Because a strategy's only window to
the world is `Context`, the loading mechanism can change later without
touching strategy code.

**Rhai scripts** are built behind the `rhai` cargo feature (off by
default). `strategy.name = "rhai"` and `strategy.params.script` names the
file; the other params are the script's own. One adapter
(`strategy::script::rhai::RhaiStrategy`) implements `Strategy` and calls the
script's functions of the same names (`on_candle(ctx, candle)` and the
rest), so the engine, risk and brokers see an ordinary strategy and a script
runs unchanged in backtest and live. The governing constraints, and how
each is kept:

- **Exact money.** Rhai is built without floats and with `decimal`: a
  literal like `0.001` is a `rust_decimal::Decimal`, and every price and
  quantity crosses as one. A TOML float in the params is refused.
- **Same inputs, same decisions.** No clock, file, network, `eval` or
  `import`; maps are ordered. A script sees a snapshot of `Context` and
  nothing else.
- **Bounded.** One million operations per hook call, call depth and sizes
  capped. A runaway loop fails within a fraction of a second.
- **Loud failure.** Any error (a `throw`, a type error, the budget) sets
  `Strategy::fault`, and the run stops before routing anything the
  failing call returned.
- **Restart.** The script keeps its state in `this`, a map saved after
  every hook in an envelope carrying the script's SHA-256. Only the same
  script gets it back, and only through its own `restore(saved, ctx)`,
  which checks it against the books or refuses.

`strategies/sma_trend.rhai` ports the built-in `sma_trend`, and a test
requires identical fills over 2,000 generated bars with three parameter
sets, plus the restart property. Speed, measured in a release build on six
months of 1m ETH bars (265,000): native 2.9 s, the script 11.8 s (about
35 µs a bar, the interpreter's), a no-op script 2.2 s. Candles reach the
script shared, not copied, and `ctx.history(id, n)` hands over only the
newest `n`, so the cost doesn't grow with `history_len` (building the whole
history every bar at `history_len` 500 took 30 s). Fine at candle
frequency.

**Lua scripts** (`lua` feature, `strategy.name = "lua"`) bind the same
API to Lua 5.4 through `mlua` (bundled C source, `send`). The context
snapshot, candle mirror and state envelope are shared with Rhai
(`strategy::script`); only the language binding differs. The constraint
that shapes it is exact money: Lua's numbers are binary floats and
64-bit integers, so money is a decimal userdata (`dec("0.001")`) with
exact arithmetic metamethods; a float literal refuses the script at build,
the float functions of `math` are removed, and a float made at run time
(`/` between integers) fails the hook it reaches the host in (an
argument, a decimal operation or `state`). The sandbox is the libraries
loaded (`table`, `string` without `dump`, `utf8`, integer `math`) minus
`load`, `dofile`, `require`, `collectgarbage` and the raw/metatable
functions; a VM instruction count (10 million per hook) and a 64 MiB
memory limit bound it; globals are read-only after the chunk's top level
defines the hooks, so state lives in the saved `state` table.
`strategies/sma_trend.lua` makes the built-in's fills exactly (the Rhai
port's 2,000-bar walk, three parameter sets) and passes the restart
check. Speed on the same 265,000 1m bars (2026-12-07, release): native
2.5 s, Rhai 17.0 s, Lua 24.2 s, a no-op Lua script 6.3 s; each decimal
operation allocates a userdata, which is where Lua loses to Rhai's
native decimals. All three gave the same report.

## Console

`trade-bot console` serves a local page (loopback only) for editing Rhai
strategies and backtesting them. It adds no second backtester: requests
become the same arguments the `backtest` command takes and run through
the same function, and the benchmark is the `buy_and_hold` strategy on
the same dates and costs. So a result on the page is the CLI's result.
The benchmark buys once with 99% of the cash unless its amount field
says otherwise (`--benchmark-amount`): a strategy that deploys $1,000 of
$3,000 is compared with holding $1,000, not $2,970. Bootstrap ranges of
the difference, the cost sweep and beta all compare whatever two curves
they get, so unequal exposure shows up in them as edge or lag. On a
perpetual venue `--benchmark-leverage` sets the benchmark's own leverage
(default the run's): a 2x hold is liquidated where a 1x hold is not.
Both columns also show Sortino, time in market, CAGR, Calmar, longest
drawdown, profit factor, expectancy, turnover, one-day VaR / CVaR at
95%, fees paid and Sharpe
over a rate series (`tbill_3m` by default; empty means Sharpe over zero
only), the same figures as `backtest --risk-free`. An optional rate for
idle cash (and its share) is `backtest --cash-interest`, applied to both
columns and shown as an assumed line. The strategy column
adds beta and correlation of its per-step returns against the benchmark's
(`Report::versus`, over the close times both curves share). Beta near 1
with correlation near 1 means the strategy is the benchmark with costs.

Its chart (`console::chart`) is TradingView Lightweight Charts 5.4.0
(Apache-2.0), vendored unmodified in `crates/api/src/vendor/` with its
license, TradingView's NOTICE and a record of the npm tarball's
`dist.integrity` and the file's SHA-256 (pinned by a test), embedded and
served by `api::vendor` at a versioned path, so neither page reaches a
CDN. Both pages keep the chart's attribution logo and print the notice, as
the license asks.
- **Bars:** `GET /api/bars?venue&symbol&interval&from&to&limit` reads the
  `fetch-data` cache: bars opening in `[from, to)` (UTC ms), at most 5000
  per answer plus `next` (the next page's `from`) and the series' first and
  last open times. The page loads up to 40 pages. The last series read is
  kept while its file's size and mtime are unchanged (a range arrives in
  several requests). Prices and volumes stay decimal text; the page turns
  them into numbers for drawing only. Optional `source` + `source_symbols`
  (the backtest form's *Bars from* / *Source tickers*) read through the
  same path as `backtest --source` (`SourceArgs::data_dir`: the source's
  series re-cut to the venue symbol), and so do the backtest's strategy
  lines: after a sourced backtest both pages pass its source for its own
  symbols, so the candles under the fills are the bars it traded on.
- **Fills:** the backtest answer lists every fill as the report booked it
  (`Report.trades`: the fill, what a closing fill realized, the order
  behind it). The engine records every accepted order in `RunReport.placed`
  (kind, reduce-only, and for its own closes the reason), so the page can
  tell a stop's fill from a market one and the engine's exit from the
  strategy's; a fill under an id the run never placed is the venue's forced
  close (paper liquidation, CFD close-out). At most 20,000 are listed (a
  note says when more filled).
- **Curves:** equity (thinned to about 2000 points, as before) and the
  drawdown below the running peak at the same points, the peak taken over
  every point so a thinned-out high still counts; the benchmark's curve
  comes with its own outcome. The page draws them on the bar they close
  (close + 1 ms − interval), in panes of the same chart, so they share the
  price chart's time axis.
- **Strategy lines:** `Strategy::overlay(instrument, bars)` (default
  none) values the lines a decision compares with at the newest of `bars`,
  through the same window function the decision calls (`indicator::sma`,
  `indicator::donchian`, the strategies' band and level helpers,
  `indicator::supertrend`, `indicator::ichimoku`). The console calls it for
  each bar of each symbol in the range with at most `history_len` bars up
  to it (earlier cached bars as warm-up), so a value never sees a later
  bar. The engine never calls it. Raw cached bars: a split inside the range
  isn't rescaled as the engine's history is. Over 100,000 bars per symbol,
  no lines (note).
- **Oscillator panes:** `Strategy::overlay_panes()` (default none) names
  which of those lines go in a pane of their own under the price
  (`OscillatorPane { name, lines, histograms, levels }`: rsi_reversion's
  RSI at oversold / overbought, macd_cross's MACD, signal and histogram,
  stochastic's %K / %D at its levels); any other line is a price line.
  `strategy::chart_lines` (shared with the dashboard) values a strategy's
  lines bar by bar and tags each `ChartLine` with its pane, levels and
  histogram flag. Display only, like `overlay`. The pages put each
  oscillator pane right under the price, then equity and drawdown.
- **Full-window view:** `/chart` (`console/chart.html`, plain JS like the
  console page) uses the same routes (`/api/catalog`, `/api/bars`,
  `/api/examples`, `/api/backtest`) behind the same guard, and nothing
  else: no new route, no new write. The console page hands a backtest to
  it through `localStorage` (`chart:request`), never the URL. Theme, chart
  type, hidden lines and the last symbol are browser preferences in
  `localStorage`.

Its *My bots* view (`console::bots`, `GET /api/bots`) reads every bot in
`<data_dir>/bots.json` (written only through `PUT /api/bots/list`, checked
first). For each bot the console asks `/status`, `/positions` and
`/quotes` on the server side, since a page can't read another origin.
Only bots on that list are asked, and only with GETs, so the page can't
use the console to reach any other address.
- **Tokens:** a token comes from an env var the entry names; it is never
  stored.
- **P&L:** a bot's books hold its fills but not its cash, so the view sums
  P&L, not equity. Unrealized = qty × mark − cost basis. The mark is the
  bot's live bid (long) or ask (short) when that quote is newer than its
  last bar, else the last close.
- **Totals:** per quote currency, taken from the venue (eToro is USD) or
  the symbol's suffix. There is no conversion rate.
- **Kill switches:** tripped markers under `<data_dir>/kill-switch/` are
  listed.
- **Venues:** `venue_shares` sums the marked value per (venue, currency)
  over the bots that answered (venue = the instrument id's venue part,
  perps by |qty| × mark either side) and divides by that currency's total
  (4 dp). The page colours a venue above the user's share threshold
  (localStorage `bots:venue_warn`, like the market panel's thresholds:
  per browser, colour only). Unanswered bots go to `missing`, never into
  a total. No venue is asked and no key is held: the view is the bots'
  own books.

*Services on this machine* (`console::services`, `GET /api/services`,
`POST /api/services/{name}` with `{action, confirm}`) lists the services
`trade-bot service install` wrote, read back from their files
(`service::installed`: our template's shape and a `run` command line;
other units and agents in the directory are skipped), with each one's
state from its manager, its kill-switch marker (`preflight::kill_marker`
of its config, under its working directory) and the bot-list entry it is.
- **Actions** go through the manager with a fixed argument list, never a
  shell (`service::Runner`; tests use a fake that runs nothing). systemd:
  `reset-failed`, then `start | stop | restart --no-block`. launchd: start
  = `kickstart` when loaded, else `bootstrap` of the file; stop =
  `bootout`; restart = bootout, wait until unloaded, bootstrap. Stopping is
  always the manager's SIGTERM (the bot closes out), with its timeout
  (120 s) before a kill; the console never signals a process itself.
- **Refusals:** a name not in the installed set (before any command), a
  start or restart while the kill-switch marker exists (the bot would exit
  3 anyway; the answer says how to clear it), a live service
  (`--live` in its command line, which install wrote only with both flags
  typed) without its name typed as `confirm`, and a second action on a
  service while one runs.

It reads no keys and places no orders itself. Since it can write
`strategies/*.rhai`, which a later run would execute, and start or stop
installed services, it accepts only
requests from its own page: the `Host` must be its loopback address (a
page using DNS rebinding can't pass), an `Origin` must match, and every
write is JSON, which a cross-site form can't send without a CORS
preflight that is never granted. Running paper strategies from the page,
and multi-user hosting (which would mean holding other people's keys),
are not built.

It is installable as an app (a PWA: `/app.webmanifest` and icons from
`api::app`, shared with the dashboard; no service worker, so an upgrade
never meets a stale cached page). `console --app` opens it in a
Chromium browser's app mode (else the default browser) and stops once no
page has been open for 30 s: each page holds `/api/alive`, a server-sent
event stream that never sends, and the server counts open streams. That
makes a window's lifetime the server's without a native shell: the macOS
`TradeBot.app` (`deploy/app/`) is a launcher script that starts
`console --app` in the background and returns. A webview app (Tauri) would
have added a system webview per platform (breaking the static Linux
builds) and per-OS bundling for the same page.

The page's market panel (VIX, S&P 500 vs its 200-day average, US
high-yield spread) reads the `fetch-macro` cache and refreshes it from Cboe
and FRED, keyless. Warning and alert levels are the user's, kept in the
browser, and only colour the tiles: no decision depends on them. Each
series carries a short explanation (`Indicator::about`, the tooltip; the
run dashboard keeps its own copy for raw values, kept complete by a test). A
backtest can replay the same cache to a strategy (`--indicators`, above).

## Where the design is headed

The scope ladder is **v1:** crypto spot, then US equities. **v2:** options
and perpetual futures.

- **Equities** on eToro already trade as `Spot` (eToro settles positions
  at once). A broker with real settlement (e.g. Alpaca) adds
  `AssetClass::UsEquity`, T+1 settlement in `Instrument`, and the session and corporate-action events
  that already exist as `MarketEvent` variants.
- **Perpetual futures** (USDⓈ-M) are built: backtest, paper and venue
  orders, tested on Binance's demo exchange, not yet with real money (see
  above). Coin-margined contracts, hedge mode and Multi-Assets margin are not
  supported.
- **eToro stocks** are traded as the real asset (above). CFD shorts:
  backtest, local paper (`[etoro] cfd`: live eToro prices, fills by the
  backtest's CFD model, nothing sent) and account orders (`cfd_fills =
  "venue"`: a sell from flat = 1x `sellShort` at market with a stop loss
  asked at 2× the last close; a buy closes shorts oldest first; longs
  stay real; books `-etoro-cfd.db`; checked on demo 2026-12-17). Both
  refuse what eToro's short side can't take (`check_cfd_order`: limits,
  stops, an order past flat). No leverage. Dividends reach every eToro
  run through `DividendWatch` (see eToro above); the CFD paper broker books them
  (a long receives its share after `[etoro] dividend_tax`, a short pays
  the gross), the account run's books don't yet (the account check would
  stop the run on a units mismatch, not a cash one).
