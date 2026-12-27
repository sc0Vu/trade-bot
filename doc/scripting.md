# Writing a script strategy

A strategy can be a [Rhai](https://rhai.rs) script instead of Rust: no
compiler, no rebuild. It runs in the same engine as the built-ins, so a
script's backtest and its live run make the same decisions. This page is
the whole script API; the reference implementation is
`crates/strategy/src/script/rhai.rs` and a complete example is
`strategies/sma_trend.rhai` (it makes exactly the built-in `sma_trend`'s
fills).

Script support is the cargo feature `rhai`. Release binaries and the
container have it; from source, build with `--features rhai`. The same API
exists in Lua 5.4 (feature `lua`, `strategy.name = "lua"`): see [Lua](#lua)
at the end for what differs.

## Running one

The fastest loop is the console: `make console`, open
<http://127.0.0.1:9186/>, pick *+ New script*, edit, then *Check*,
*Check lookahead* and *Run backtest*. From a config:

```toml
whitelist = ["BTCUSDT"]               # exchange.venue defaults to "binance"
[strategy]
name = "rhai"
[strategy.params]
script = "strategies/my_trend.rhai"   # relative to the working directory
coin = "BTCUSDT"                      # everything else is the script's own params
quote_amount = "100"
fee = "0.001"
slippage_bps = "5"
```

A param that names a whitelisted symbol (`coin = "BTCUSDT"`) reaches the
script as its full id (`"binance:BTCUSDT"`), so compare it with
`candle.instrument` through `instrument_id(..)` as the example does.

## How a script is called

- The engine calls the script's hooks; nothing at the top level of the
  file runs.
- A strategy decides on a **closed** candle and its market orders fill at
  the **next** candle's open (in a backtest, by the stated fill model;
  live, by the venue). It can't see anything after the current candle.
- Scripts get candles through `on_candle` only. Funding, delisting and
  trading-halt events are handled by the engine and not passed to scripts
  (the engine closes a coin before its delisting whatever the script does).
- Hooks return signals; the engine sends them through the same risk checks
  as every strategy (whitelist, lot and tick rounding, venue filters, price
  band). A refused signal comes back through `on_rejected`.

## Numbers

There are no floats. `1000` and `-3` are integers; any number with a
decimal point (`0.001`, `1e-3`) is an exact decimal. They mix in
arithmetic. Every price, quantity and amount the host hands over is a
decimal, and every money argument accepts an integer or a decimal.

Money in params is a TOML string (`fee = "0.001"`); turn it into a number
with `parse_decimal(p.fee)`. A TOML float in params is refused.

Available math: `+ - * / % **`, `abs`, `min`, `max`, `round(dp)`,
`floor`, `ceiling`, `sqrt`, `to_decimal`, `to_int`, `parse_decimal`,
`parse_int`. Use the instrument's own functions (below) for anything that
touches lots, ticks or notional; never round by hand.

## Hooks

All optional. Each `on_*` hook returns `()`, one signal, or an array of
signals.

| Hook | When |
|---|---|
| `check_params(params)` | At build, before anything trades. `throw "reason"` refuses the config. |
| `on_start(ctx)` | Once, after the books are loaded. |
| `on_candle(ctx, candle)` | Every closed candle of every whitelisted instrument. |
| `on_fill(ctx, fill)` | Each fill of one of its orders, before that candle joins the history. |
| `on_order(ctx, order)` | An order it sent was accepted (learn its id to cancel it later). |
| `on_rejected(ctx, signal, reason)` | A signal was refused (risk or venue). |
| `restore(saved, ctx)` | On restart, with the state the last run saved: return `()` to take it, or a string saying why it contradicts the books (then the script starts fresh). No `restore` = always fresh. |

## `ctx`

A read-only snapshot, fresh for each hook call.

| Member | Gives |
|---|---|
| `ctx.now` | Current event time, ms (`()` before the first event) |
| `ctx.params` | The params map |
| `ctx.instruments` | Ids in the universe |
| `ctx.instrument(id)` | Instrument, or `()` outside the universe |
| `ctx.position(id)` | Position (flat if none) |
| `ctx.open_orders(id)` | Its working orders on `id` |
| `ctx.cancelling_orders(id)` | Orders it cancelled that may still fill |
| `ctx.history(id, n)` | The newest `n` closed candles, oldest first, ending at the current one |
| `ctx.history(id)` | All of them (costs time in proportion to `history_len`: prefer the `n` form) |
| `ctx.last_candle(id)` | The latest candle, or `()` |
| `ctx.indicator(series)` | The newest known value of a market-wide series (`"vix"`, `"sp500"`, `"hy_oas"`), or `()` |
| `ctx.indicator_history(series, n)` | Its newest `n` known values, oldest day first |
| `ctx.filings(id)` | The issuer's known SEC 8-K filings, oldest first, at most 32 |
| `ctx.filed(id, item)` | When the newest known filing reporting 8-K `item` (`"1.03"`) became known, ms, or `()`; never forgets |
| `ctx.depegged(asset)` | Whether `asset`'s USD peg is broken (`"USDT"`, `"USDC"`) |
| `ctx.quote_depegged(id)` | Whether `id`'s quote asset is depegged |

Ids are strings (`"binance:BTCUSDT"`); `instrument_id(s)` normalizes one
for comparing with `candle.instrument`. Sides are `"buy"` / `"sell"`;
times are ms integers.

## Types

- **Candle**: `instrument open_time close_time open high low close volume quote_volume`
- **Instrument**: `id base quote tick_size lot_size min_qty min_notional`, and
  - `round_qty(q)`: down to the lot
  - `round_price(p, side)`: to the tick, toward the passive side
  - `market_price(reference, side)`: a reference price rounded against you
  - `notional(q, p)`, `qty_for(notional, p)` (`()` if it fails the filters)
  - `order_ok(q, p)`, `market_ok(q, reference, side)`: would the venue take it
  - `round_price`, `market_price` and `notional` throw (the hook faults, the
    run stops) on a value past the decimal range (~7.9e28) rather than
    crash the bot; `qty_for` gives `()`
- **Position**: `instrument qty cost_basis realized_pnl is_flat` (`qty` is
  negative for a short on a perpetual)
- **Order**: `id instrument side kind` (`market` `limit` `stop_market`
  `stop_limit`) `qty quote price stop created_at` (`()` where not set)
- **Fill**: `order_id instrument side qty price liquidity ts fee_kind`
  (`base` `quote` `other`) `fee_amount fee_asset fee_value`
- **Signal** (in `on_rejected`): `action` (`submit` `reduce` `cancel`)
  `instrument side order_id`
- **Indicator**: `series day value known_at`. `day` is 00:00 UTC of the
  day the value describes; `known_at` is when it became public, at or
  after that day's end. The script sees a value only from `known_at` on,
  so it can't read ahead.
- **Filing**: `instrument form items accession accepted_at known_at`, and
  `has_item(item)`. `items` is an array of 8-K item numbers (`"1.03"`
  bankruptcy, `"3.01"` listing notice, `"2.02"` results); `known_at` is
  EDGAR's acceptance plus 15 minutes, and the script sees the filing only
  from then on.

## Market-wide series

`ctx.indicator` reads series that aren't instruments: VIX, the S&P 500,
the high-yield spread. Each value arrives when it became known, not on the
day it describes, so the newest one usually describes yesterday or
earlier. Two rules for using them:

- **Treat missing data as risk-off.** No value yet, or a value whose
  `day` is old (`ctx.now - v.day` above a few days: the source stopped),
  should block entries, not wave them through.
- **Same timing in backtest and run.** `backtest --indicators vix,sp500`
  (and the console's *Indicators* field) replays what `fetch-macro`
  cached, each value known 2 days after the day it describes: the sources
  don't record publication times, and erring late only delays a reaction,
  where erring early would let the backtest trade on news it couldn't
  have had. A run gets them from its config's `[indicators] series`,
  downloaded during the run and released by the same rule; without that
  section a script that requires them never buys. Series: `vix sp500
  hy_oas nasdaq baa10y stlfsi`, rates `fed_funds tbill_3m ust_2y ust_10y
  curve_10y2y curve_10y3m real_10y breakeven_10y usd_broad`, and `vix3m
  crypto_fng stablecoins net_liquidity` (raw values: an index level, a
  percent, $ billions; the VIX term structure is `vix / vix3m`).

`strategies/regime_trend.rhai` is the worked example: `sma_trend`, but no
buys and the holding sold while VIX is above `vix_max` or the S&P 500 is
below the mean of its last `sp500_days` values, or either is missing or
older than `max_age_days`. Optional `vix_term_max` (needs `vix3m`)
adds a gate on the VIX term structure: risk-off while `vix / vix3m`
is above it. Tests require it to fill exactly like `sma_trend` while
calm, never buy without data, stay out while risk-off (the term gate
too: inverted or missing VIX3M), and pass the lookahead check with its
series rewritten after each cut.

Measured 2026-12-07 (`make macro-backtest`, params in
`config/examples/macro/`): BTC 4h 2018–2026, the gate returned +27.2%
against +49.1% for `sma_trend` ungated and +114.3% for holding, with a
drawdown of 20.1% against 24.7% and 55.3%. No edge on these params, and
none tuned: a walk-forward sweep (picked on 365 days, scored on the next
90) chained +83.0% for the gate against +109.9% for the ungated rule.

## Filings and depegs

`ctx.filings`, `ctx.filed`, `ctx.depegged` and `ctx.quote_depegged` read
the same events the engine's gates read: SEC 8-K filings of a stock's
issuer (`backtest --filings AAPL,..`, a run's `[filings]`) and stablecoin
depegs (`backtest --depeg USDT,USDC`, a run's `[depeg]`); the console's
backtest form has the same fields. Without them the lists stay empty and
the flags false, so a script must not read "no filing" as "safe" unless
the source is configured. The gates already refuse opening orders after a
bankruptcy filing (and, if asked, a listing notice) or while the quote is
depegged; a script reads these to act earlier or differently (exit, size
down). `filed` keeps every item ever seen, while `filings` keeps only the
newest 32 per issuer.

```rhai
fn on_candle(ctx, c) {
    let bk = ctx.filed(c.instrument, "1.03");
    if type_of(bk) != "()" && ctx.now - bk < 365 * 86400000 { return; } // no buys a year after
    if ctx.quote_depegged(c.instrument) { return; }
}
```

## Signals

| Function | Order |
|---|---|
| `market_buy(id, qty)` / `market_sell(id, qty)` | Market, base quantity |
| `market_buy_quote(id, quote)` | Market buy spending at most `quote`, fees included |
| `limit_buy(id, qty, price)` / `limit_sell(..)` | Limit, GTC; a 4th argument `"ioc"` / `"fok"` / `"gtc"` sets time in force |
| `stop_buy(id, qty, stop)` / `stop_sell(..)` | Stop-market |
| `stop_limit_buy(id, qty, stop, limit)` / `stop_limit_sell(..)` | Stop-limit |
| `market_reduce(id, side, qty)` | Reduce-only market: never opens or flips a position |
| `cancel(order_id)` | Cancel one of its working orders |
| `adjust_margin(id, delta)` | Isolated perpetual: move `delta` quote into (+) or out of (−) the position's margin; no order, refused without an isolated position |

On eToro, IOC/FOK limits and stops are refused (the venue has no such
order).

## State

`this` is one map, empty at build, kept across hooks:
`this.held = true;`. It is saved after every hook, so it may hold only
`()`, booleans, integers, decimals, strings, arrays and maps; anything else
stops the run. Saved state is handed back only to the exact same script
(by SHA-256): an edited script starts fresh.

Prefer deriving decisions from `ctx.position` and `ctx.history` over
remembering them in `this`: positions and history are rebuilt on a
restart, and a script that needs nothing else restarts cleanly.

## Sandbox

No files, network, clock, randomness, `eval` or `import`; `print` and
`debug` go to the log. Each hook call may run at most 1,000,000
operations and nest 64 calls deep; strings, arrays and maps have size
caps. Any error (a `throw`, a type mismatch, the budget) stops the run
before anything the failing call returned is sent.

## A complete example

```rust
// Long while the close is above its 20-bar average, cash below.

fn check_params(p) {
    instrument_id(p.coin);
    if parse_decimal(p.quote_amount) <= 0 { throw "quote_amount must be positive"; }
    parse_decimal(p.fee);
    parse_decimal(p.slippage_bps);
}

fn on_candle(ctx, c) {
    let p = ctx.params;
    let coin = instrument_id(p.coin);
    // Only this coin's candles, and never decide twice while an order works.
    if c.instrument != coin || ctx.open_orders(coin).len() > 0 { return; }

    let n = 20;
    let hist = ctx.history(coin, n);
    if hist.len() < n { return; }
    let sum = 0;
    for b in hist { sum += b.close; }
    let sma = sum / n;

    // "Long" = holding something a sale would actually pass the filters
    // for; a fee's dust counts as cash, or the script could never buy again.
    let inst = ctx.instrument(coin);
    let units = inst.round_qty(ctx.position(coin).qty);
    let long = inst.market_ok(units, c.close, "sell");

    if !long && c.close > sma { return market_buy_quote(coin, parse_decimal(p.quote_amount)); }
    if long && c.close < sma { return market_sell(coin, units); }
}

fn restore(saved, ctx) {}   // stateless: any saved state is fine
```

## Before trusting a script

1. **Check**: it builds and its `check_params` accepts the params.
2. **Check lookahead**: rewriting the future at 10 cut points must not
   change any decision or fill before them. A vacuous pass (the strategy
   never traded) proves nothing.
3. **Check restart**: stopping and restarting from the saved state at up
   to 10 points must not change the fills. A script that keeps decisions
   in `this` needs a `restore` that takes them back (or derives them from
   the books). A pass with no restart while holding a position tested
   little.
4. **Backtest against buy-and-hold**, after realistic fee and slippage, on
   data with no warnings (the backtest flags bars that moved over 30%: an
   unadjusted split or a bad print). A strategy that can't beat holding
   has no edge there.
5. **Paper run** before real money; real money needs the three locks.

## Lua

`strategy.name = "lua"` runs a Lua 5.4 script with the same hooks, `ctx`,
types and signal functions as above; `strategies/sma_trend.lua` is the
port of `sma_trend` (identical fills, tested, and through a restart).
What differs is Lua's idiom and its numbers:

- **Money is `dec(..)`.** Lua numbers are 64-bit integers and binary
  floats. Every price, quantity and amount from the host is a decimal
  value with exact `+ - * / %`, unary `-`, comparisons, `..` and
  `tostring`; integers mix in. Make one with `dec("0.001")` (or
  `parse_decimal`, or `dec(3)`). A float literal (`0.5`, `1e-3`) refuses
  the script at build; `math.sqrt` and the other float functions are
  gone; `/` between two integers gives a float in Lua, which fails the
  hook when it reaches money, a decimal or `state`: use `//` or decimals.
  Decimal methods: `round_dp(n)`, `floor`, `ceil`, `trunc`, `abs`,
  `sqrt` (`nil` if negative), `to_int`, `is_zero`.
- **Hooks are global functions** (`function on_candle(ctx, c) .. end`);
  return `nil`, a signal or a list `{ .. }` of signals. `check_params`
  refuses with `error("..")`. The file's top level runs once at build to
  define them; after that globals are read-only.
- **State is the global table `state`** (instead of `this`): saved after
  every hook, holding only `nil`, booleans, integers, decimals, strings
  and tables of them (a list when the keys are 1..n, else string keys).
  Don't keep state in a `local` above a function: it isn't saved, so a
  restart would change the decisions (*Check restart* finds it).
  `restore(saved, ctx)` copies what it keeps into `state` and returns
  `nil`, or returns a reason string.
- **Methods take `:`**: `ctx:history(id, n)`, `ctx:position(id)`,
  `inst:round_qty(q)`, `inst:market_ok(units, c.close, "sell")`. Fields
  take `.`: `ctx.now`, `ctx.params`, `c.close`, `pos.qty`. Lists are
  sequences from 1 (`#hist`, `hist[1]` = oldest).
- **Sandbox**: `table`, `string` (no `dump`), `utf8` and integer `math`;
  no `io`, `os`, `debug`, `require`, `load`, `dofile`, `collectgarbage`,
  `setmetatable`. Each hook call may run 10 million VM instructions; the
  whole script may hold 64 MiB.
- **Speed**: slower than Rhai, each decimal operation allocating a value
  (six months of 1m bars: built-in 2.5 s, Rhai 17 s, Lua 24 s, measured
  2026-12-07). Fine at candle intervals.
- The console edits and runs Rhai scripts only; run a Lua script with
  `backtest --strategy lua --params ..` or from a config.

```lua
function on_candle(ctx, c)
  local hist = ctx:history(c.instrument, 2)   -- only the newest 2 bars
  if #hist < 2 then return end
  if c.close > hist[1].close and ctx:position(c.instrument).is_flat then
    return market_buy_quote(c.instrument, dec("100"))
  end
end
```
