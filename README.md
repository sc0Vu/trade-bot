# trade-bot

An event-driven trading bot in Rust. It backtests, paper trades and sends
orders on several venues and asset classes: Binance spot (testnet, Demo
Trading, live), Binance USDⓈ-M perpetuals, Binance.US, OKX spot, eToro
(stocks and crypto as the real asset, and 1x stock CFDs), and, for data and
local paper trading only, MAX, Bybit, Hyperliquid perpetuals and Alpaca US
stocks. Revolut X is history only (backtests; runs are refused). What each
venue supports, and what has actually been run against it, is in the
[venue capability matrix](doc/venues/README.md).

The core idea: **a backtest and a live run execute the same strategy code
through the same engine loop.** Only the provider differs, either cached
candles with a simulated broker or a venue's live feed with a real (or
local paper) broker. If the two ever behaved differently in a way a
strategy could see, that would be a bug.

> **Status: v1.** Backtesting and paper trading are the supported paths:
> venue-side fake money (Binance testnet or Demo Trading, Binance futures
> demo, eToro's demo account) or the local paper broker on a venue's live
> bars. Real-money orders are implemented for Binance spot, Binance USDⓈ-M,
> Binance.US, OKX and eToro, behind three separate locks, and **none of
> them has been run with real money**. OKX and Binance.US orders have never
> been sent at all, not even to a demo account. No strategy here has a
> demonstrated edge: no published measurement
> ([results](https://sc0vu.github.io/trade-bot/results.html)) holds up
> after costs and out of sample, and backtest results come from a stated
> fill model, not a promise.

[![Deploy to Render](https://render.com/images/deploy-to-render-button.svg)](https://render.com/deploy?repo=https://github.com/sc0Vu/trade-bot)
[![Deploy on any VPS](https://img.shields.io/badge/Deploy-any%20VPS-0080FF)](deploy/vps/README.md)

Both deploy paper trading on testnet. You add the API keys yourself:
Render asks for them on its deploy form (stored by Render, never in the
repository). On a VPS you write them to a file on the server after logging
in. Render: a paid worker plan with a disk (Frankfurt), and the bot starts
only once you upload your config as a Secret File (see
[Containers and Render](#containers-and-render)).

## Contents

- [Safety model](#safety-model)
- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Strategies](#strategies)
- [Backtesting](#backtesting)
- [Data sources](#data-sources)
- [Console (web)](#console-web)
- [Filings and depegs](#filings-and-depegs)
- [Market indicators](#market-indicators)
- [Research notes](#research-notes)
- [Paper and live trading](#paper-and-live-trading)
- [Running as a service](#running-as-a-service)
- [Containers and Render](#containers-and-render)
- [Commands](#commands)
- [Project layout](#project-layout)
- [Known limitations](#known-limitations)
- [Development](#development)
- [License](#license)

What runs where: [doc/venues/README.md](doc/venues/README.md). More depth:
[doc/architecture.md](doc/architecture.md); writing strategies:
[doc/scripting.md](doc/scripting.md) (scripts),
[doc/builtin-strategies.md](doc/builtin-strategies.md) (Rust). Project page:
<https://sc0vu.github.io/trade-bot/>.

## Safety model

These rules are invariants in the code, not just conventions:

- **Money is exact.** Prices, quantities, balances and fees are
  `rust_decimal::Decimal` wrapped in unit types (`Price`, `Qty`, `Notional`),
  never floats. Config and data files take money as strings
  (`fee = "0.001"`); a bare number is an error, because it would pass through
  a float first.
- **No lookahead.** A strategy sees market data only up to the current,
  closed candle. An order decided on a candle fills no earlier than the next
  one. A test rewrites every candle after time *t* and requires that nothing
  up to *t* changes.
- **Secrets come from the environment only.** API keys are read from
  `BINANCE_API_KEY` and `BINANCE_API_SECRET` (Binance spot and futures) or
  `ETORO_PUBLIC_KEY` and `ETORO_PRIVATE_KEY` (eToro), or from the variables
  a config names in `exchange.key_env` / `secret_env`. No config field can
  hold a key itself: `api_key = …` in a file is an unknown-field error.
- **Safe by default.** The default is paper trading on testnet. Real money
  needs all three of `mode = "live"` in config, `exchange.network = "live"`,
  and `run --live --i-understand` typed on the command line. There is
  deliberately no `make` target for live.
- **A drawdown limit the strategy can't override.** With `[engine]
  kill_drawdown` set, the engine closes every position and stops the run
  once equity falls that far from its peak, and refuses to start again
  until someone runs it with `--clear-kill-switch`.
- **A daily loss limit.** With `[engine] daily_loss` set, once the run
  has lost that much since the UTC day began, the engine refuses orders
  that would open or add until the next UTC day (sales and reductions
  pass; `daily_loss_flatten = true` also closes everything). The day
  survives a restart. Backtests apply the same rule (`--daily-loss`).
- **An exposure budget per bot.** With `[limits] max_exposure` set, the
  engine refuses any order that would take what the bot holds (each
  position at its last close, perps by notional either side, plus its
  working orders) past that amount. Sales and reductions always pass.
  Backtests apply the same rule (`--max-exposure`). Orders sent on the
  same bar count against each other.
- **Budgets for coins that move together.** `[limits.groups.<name>]`
  (`symbols`, `max_exposure`) caps what a set of instruments may hold
  together (three large caps, BTC beside its miners), with the same
  valuation and the same exits-always-pass rule; a symbol may sit in
  several groups. Backtests: `--group name=SYM,SYM:amount`.
- **A cap per venue account.** With `[limits] account_max` set on a run
  with orders, the broker reads the account before any order that could
  open or grow a position and refuses it if the account's holdings plus
  every order open on it (other bots and manual trades included) would
  pass the cap. Bots on the same machine sharing the account also count
  each other's orders not yet on the venue, so together they stay under
  it; bots on other machines are seen once their orders are on the venue
  (both can still overshoot when they decide within one read, ≤ 5 s, of
  each other), or at once when they share a Redis (`[limits] share_url`).
  If the account or the shared reservations can't be read, opening orders
  are refused until they can. Sub-accounts, each funded with its share,
  remain the strongest guarantee: the venue itself enforces them.
- **Bankruptcy filings and broken stablecoin pegs gate new positions.**
  With `[filings]` (US stocks) the engine refuses orders that open or add
  on a stock for a year after its issuer files an SEC 8-K with item 1.03
  (bankruptcy), or 3.01 (listing notice); with `[depeg]` it refuses them on
  every instrument quoted in USDT or USDC while that coin trades more than
  2% from $1. Sells always go through; optional exits close the position.
  Backtests replay both (`--filings`, `--depeg`) by the same timing rule
  ([Filings and depegs](#filings-and-depegs)).
- **Books checked against the account while running.** A run that sends
  orders stops when its books and the account disagree: eToro at each bar,
  Binance futures at each bar, Binance spot once a minute while idle (the
  books may hold less of a coin than the account, never more).
  `trade-bot audit` checks the whole record on demand.
- **Failures are rehearsed per venue.** A crash before a submit, a reply
  lost after the venue took the order, a fill read twice, a partial fill
  then restart, a cancel racing a fill, the database failing after a fill,
  a lost stream, and an unknown order carrying the bot's tag: each has a
  named offline test for Binance spot, Binance futures, OKX, eToro and
  persisted paper books ([fault matrix](doc/fault-matrix.md); a test keeps
  the page in step with the code).

## Quick start

On Linux or macOS, install the latest release (checksum verified, into
`~/.local/bin`; the example configs and scripts go to
`~/.local/share/trade-bot`):

```sh
curl -fsSL https://sc0vu.github.io/trade-bot/install.sh | sh
```

The script is [`site/install.sh`](site/install.sh); `VERSION=0.7.0` pins a
release, `INSTALL_DIR` / `SHARE_DIR` move it, `APP=1` adds the macOS
[app](#console-web). Or by hand: prebuilt
binaries for Linux (x86_64, arm64; glibc 2.35+), macOS (Apple
silicon, Intel) and Windows (x86_64) are on the
[releases page](https://github.com/sc0Vu/trade-bot/releases). Each archive
holds `trade-bot`, which is the same program as `cargo run -p cli --`
below, plus `config/config.example.toml` and the examples. Check it
against `SHA256SUMS`. Then `trade-bot run --paper` replaces
`make run-paper`.

To build from source you need Rust (the toolchain is pinned in
`rust-toolchain.toml` and `rustup` installs it automatically) and about
1 GB of disk for the build.

```sh
git clone <this repo> && cd trade-bot
make check                      # format, lint, docs, tests

# Cache public history (no API key needed) and backtest on it.
make fetch-data SYMBOL=BTCUSDT FROM=2024-01-01
make backtest STRATEGY=buy_and_hold SYMBOL=BTCUSDT \
     FROM=2024-01-01 TO=2024-06-01 SLIPPAGE_BPS=5 PARAMS=my-params.toml
```

`my-params.toml` holds the strategy's parameters, for example:

```toml
coin = "BTCUSDT"
quote_amount = "1000"
fee = "0.001"        # match the backtest's fee
slippage_bps = "5"   # match SLIPPAGE_BPS
```

To paper trade, see [Paper and live trading](#paper-and-live-trading).

## Configuration

`run` reads `config/config.toml` (or `--config <file>`, or `BOT_CONFIG`),
then applies `BOT_*` environment variables on top, nested with `__`:

```sh
BOT_EXCHANGE__NETWORK=demo BOT_STRATEGY__NAME=sma_trend cargo run -p cli -- run --paper
```

Start from the documented example, which a test loads so it can't go stale:

```sh
cp config/config.example.toml config/config.toml
```

[`config/examples/`](config/examples/README.md) has a complete config for
each built-in strategy (paper on testnet, textbook params), runnable as
`run --paper --config config/examples/<strategy>.toml`. The binary carries
them too, so this works without the repository:

```sh
trade-bot config list                          # strategies, one line each
trade-bot config init                          # asks: strategy, venue, coins, interval, costs, params
trade-bot config init --strategy sma_trend     # writes config/config.toml from its example as is
trade-bot config check                         # what `run` would refuse, without connecting
trade-bot config check --config my.toml --live # as `run --live` (config's two locks)
trade-bot config check --env-file ~/.trade-bot.env  # keys from the service's file, not the shell
```

`config init` without `--strategy` (or with `-i`) asks for each setting.
Each default comes from the strategy's example, and each param's help is the
example's comment beside it. Changing the coins renames them in the params.
On eToro it asks the market: US stocks and ETFs (regular hours, which
adds `.RTH`, or extended = eToro's 24/5 session; daily bars by default) or crypto (`BTC`, not
`BTCUSDT`). Money answers must be exact decimals, and a bare `0.5` in a table is
refused. Nothing is written until the config loads and the strategy builds;
otherwise the questions repeat with your answers as defaults. It writes
paper configs only (testnet or demo, or local paper fills on MAX and
USDⓈ-M) and never asks for keys: going live stays a deliberate edit of
`mode` and `exchange.network`.

`config check` loads the config as `run` does (file, then `BOT_*`), and
reports every refusal at once: the live gate, a URL override pointing a
fake-money run at mainnet, keys missing from the environment (names only;
values are never printed), the API token, the strategy's params, a
tripped kill switch. It also shows where the run keeps its books. It
connects to nothing, so a bad key, an unlisted symbol or the balance only
show at `run`. Exit status 1 when `run` would refuse. With `--env-file`
the keys are read from that file, the one `service install --env-file`
gets: refused unless chmod 600, `KEY=value` lines only (no `export`, no
`$`, backquotes, backslashes or inner quotes, which systemd and launchd
would read differently). `--i-understand` is
never accepted there: it is typed at each live start.

`config/config.toml` and `config/*.local.toml` are gitignored. Unknown keys
are errors, so a typo fails loudly instead of falling back to a default.

| Section | Field | Meaning |
|---|---|---|
| top level | `mode` | `"paper"` (default) or `"live"` |
| top level | `name` | Optional bot name (`a-z 0-9 _ -`, up to 64). Several bots on one machine each get their own default database (`data/<network>[-usdm\|-etoro]-<name>.db`) and kill-switch marker; also give each its own `[api] listen` port if the API is on. Two runs on the same database are refused: the second names the first's process id (lock file `<db>.lock`, freed when that run ends, even by a crash). Two bots sending orders on the same symbol of the same account and network are refused too, whatever their databases (other sub-account keys are fine; local paper runs aren't locked) |
| top level | `whitelist` | The only instruments the bot may trade, bare symbols on `exchange.venue`, e.g. `["BTCUSDT"]`, or full ids (`["binance:BTCUSDT"]`). In strategy params, a string naming a whitelisted symbol (`coin = "BTCUSDT"`, `coins = [...]`, map keys) gets its venue too; a symbol on two venues (a spot + perpetual hedge) must be written in full |
| `[exchange]` | `venue` | `"binance"` (default, spot), `"binance-usdm"` (perpetuals), `"etoro"`, `"max"`, `"binance-us"`, `"okx"` (spot: local paper with `[paper]`, orders on demo trading or production without), `"bybit"` (spot, local paper only), `"hyperliquid"` (perpetuals, keyless, local paper only) or `"revolut-x"` (data and backtests only); the whitelist must use the same venue |
| `[exchange]` | `network` | `"testnet"` (default), `"demo"` or `"live"` |
| `[exchange]` | `interval` | Candle width: `1s`, `1m`, `5m`, `15m`, `1h`, `4h`, `1d` |
| `[exchange]` | `http_timeout_secs` | Longest one REST request may take (default 10) |
| `[exchange]` | `rest_url`, `ws_url` | Host overrides; a paper run refuses real-money hosts |
| `[exchange]` | `max_outage_secs` | Longest market-data outage before the run stops (default 600) |
| `[exchange]` | `key_env`, `secret_env`, `passphrase_env` (OKX only) | Names of the environment variables holding this run's keys (default `BINANCE_API_KEY` / `BINANCE_API_SECRET`, eToro `ETORO_PUBLIC_KEY` / `ETORO_PRIVATE_KEY`, OKX `OKX_API_KEY` / `OKX_API_SECRET` / `OKX_API_PASSPHRASE`). Name others to run several accounts, such as Binance sub-accounts (each has its own key), side by side: give each run its own `name` too, so each keeps its own books |
| `[exchange]` | `rate_budget` | Share of the venue's request limits this run uses, as a string (default `"0.8"`). Binance limits per IP and eToro per key, whatever the process: runs sharing one should split it (`"0.4"` each for two) |
| `[exchange]` | `rate_limit_share`, `rate_scope` | Share the request limits dynamically instead: each bot of a scope counts its requests in one window log in the Redis at `[limits] share_url` (required). Binance weight per `rate_scope` (the same name on every bot behind one public IP) and host, Binance orders and eToro per key (hashed). Redis unreachable at start → refused; mid-run → each bot by its own limits until it answers (warned once; venue usage headers still apply). Binance orders routes and eToro only |
| `[exchange]` | `user_stream` | Binance spot: learn of fills over the user-data WebSocket, REST still authoritative (default `true`) |
| `[paper]` | `initial_cash`, `slippage_bps`, optional `fee` (omitted: the venue's own, read at start where published), optional `slippage_extended_bps` / `slippage_overnight_bps` (US pre/after-market and night, New York time) | Local paper broker for MAX, Binance.US, OKX, Bybit, Alpaca, Hyperliquid, `binance-usdm` with `fills = "local"` and eToro CFD paper |
| `[perp]` | `fills`, `leverage`, `margin`, `brackets_from`, `clearance`, `[perp.symbols.<SYMBOL>]` (`leverage`, `margin`) | Perpetuals (`binance-usdm`, `hyperliquid`): local paper fills or venue orders (Binance only), leverage, isolated or cross margin, per symbol if needed; Hyperliquid takes its brackets from its public margin tables (`brackets_from` and `fills` don't apply, `clearance` defaults to 0) |
| `[alpaca]` | `account`, `splits_file`, `dividend_tax` | Alpaca paper runs: whose key it is (`"paper"` default or `"live"`), more splits, share of a dividend withheld from a long (default `"0.3"`) |
| `[etoro]` | `w8ben_signed` | Set `true` once your W-8BEN is on file; a real account refuses US stocks without it |
| `[etoro]` | `dividend_tax` | Share of a dividend withheld from a long in a CFD paper run (string, default `"0.3"`); shorts pay it gross |
| `[earn]` | `enabled`, `ratio`, `band`, `product`, `locked_days`, `interval_minutes` | Binance live only: keep a share of idle quote cash in Simple Earn |
| `[strategy]` | `name`, `params` | A registered strategy and its own parameter table |
| `[engine]` | `history_len` | Candles of history kept per instrument (default 500) |
| `[engine]` | `delist_exit_hours` | Hours before a scheduled delisting when the engine closes the position (default 24) |
| `[engine]` | `kill_drawdown`, `kill_capital` | Kill switch, off unless both are set: once equity (`kill_capital` plus the run's P&L) falls `kill_drawdown` below its peak, the engine closes everything and stops; the next start is refused until `run --clear-kill-switch`. Backtests: `--kill-drawdown` |
| `[engine]` | `daily_loss`, `daily_loss_flatten` | Daily loss limit, off unless `daily_loss` is set (string, quote): once the run's P&L (realized plus open positions at their last close, measured at each candle) is that much below its value at the last candle before the UTC day began, orders that would open or add are refused until the next UTC day; reductions pass, working orders keep working. `daily_loss_flatten = true` also cancels every order and closes every position, once per day. The day's baseline is saved in the books, so a restart mid-day keeps it (local paper without `persist` starts flat, and fresh). Backtests: `--daily-loss`, `--daily-loss-flatten` |
| `[engine]` | `stale_after_bars` | Stale-data guard, off unless set (whole number ≥ 1): an order that would open or add on an instrument whose newest bar is more than that many of its bars older than the event being decided on is refused (no bar yet counts as stale); reductions pass. Judged by event time, so backtests refuse the same (`--stale-after-bars`). Catches a multi-coin strategy trading a coin whose feed stopped, or a decision on an indicator or funding event after the bars stopped; a market that is closed (an eToro stock over the weekend) is stale too, so set it above the longest closed stretch, in bars, or leave it off. The feed's own stall check (2 bars + 60 s without a bar stops the run) is separate |
| `[limits]` | `account_max` | Runs with orders only (Binance spot, Binance.US, Binance USDⓈ-M, OKX, eToro): the most the venue account may hold, whoever traded (string, quote). Read before each opening order (at most 5 s old): holdings plus every order open on the account, anyone's (what it could add if filled: a spot order what it brings in, a futures order how much it grows the position, stops whole, reduce-only nothing; Binance spot `/api/v3/openOrders` weight 80 per read); coins without a whitelisted pair count 0 (warned once); a failed read refuses opening orders; bots on this machine sharing the account count each other's orders not yet on the venue (`data/locks/account-<hash>/`, checked and written under one file lock: together under the cap); bots on different machines see each other's orders once on the venue, and can still overshoot by one order each when both decide within one read (≤ 5 s), unless they share a Redis (`share_url`). Refused on local paper runs |
| `[limits]` | `share_url` | Needs `account_max` or `[exchange] rate_limit_share`. A Redis every bot on the account reaches, on any machine, holding the reservations instead of the per-machine folder: `rediss://host:port/db` (TLS), plain `redis://` only to a loopback host; no password in the URL. Check and reserve happen under one Redis lock (a lease, fenced), the sum done in exact decimals by the bot; each bot keeps a heartbeat (15 s), so a crashed bot's unfilled reservations age out. Redis unreachable, slow or locked by another bot past 3 s → opening orders refused (fail closed). Keys hold a hash of the account, never the key |
| `[limits]` | `share_password_env` | Env var holding the Redis password (default `TRADEBOT_SHARE_PASSWORD`; never in a file). Required unless `share_url` is loopback; `config check` names it, never shows it |
| `[limits]` | `max_exposure` | The most this bot may hold, in the quote (string): Σ \|qty · last close\| over its books (perps by notional, long or short) plus its working orders; an order that would add past it is refused, exactly at it allowed, sales never refused. Backtests: `--max-exposure` |
| `[limits.groups.<name>]` | `symbols`, `max_exposure` | A budget over instruments that move together: `symbols` (bare or full ids, whitelisted) may hold at most `max_exposure` (string, quote) together, counted as `max_exposure` counts (gross: a long and a short in the group add up); checked after the bot-wide budget, every group holding the instrument, refusal names the group (metric code `group_exposure`). Name `[a-z0-9_]{1,32}`. Backtests: `--group name=SYM,SYM:amount`, repeatable |
| `[filings]` | `symbols`, `poll_minutes`, `listing_notice`, `exit_on_bankruptcy`, `window_days`, `data_dir` | Whitelisted US stocks whose SEC 8-Ks gate opening orders (item 1.03 bankruptcy; 3.01 listing notice only with `listing_notice = true`) for `window_days` (default 365); needs env `SEC_USER_AGENT` to download ([Filings and depegs](#filings-and-depegs)) |
| `[depeg]` | `assets`, `threshold`, `bars`, `exit`, `poll_minutes`, `data_dir` | Quote stablecoins (`USDT`, `USDC`) whose broken USD peg (default 2 hourly closes more than `"0.02"` from $1) refuses opening orders on what they quote |
| `[db]` | `url` | Where a run keeps its books; default `data/<network>.db` |
| `[metrics]` | `enabled`, `listen`, `include_money`, `allow_public` | Prometheus `/metrics` during `run`; off, loopback-only and money-free by default |
| `[api]` | `enabled`, `listen`, `allow_public` | Read-only JSON API during `run` (default `127.0.0.1:9185`); a public address needs a token in `TRADEBOT_API_TOKEN` |
| `[api]` | `dashboard` | A read-only web dashboard at `http://<listen>/` while the bot runs (needs `enabled`): positions with value and P&L (eToro: at the live bid/ask, polled every 10 s; else the last close), open orders, latest bars, a candlestick chart with fills, working orders, average entry and the strategy's lines (and a full-window chart at `/chart`), market indicators (with `[indicators]`), recent trades and orders, updated as each event is handled (server-sent events, `/events`) |
| `[log]` | `level` | What `run` logs, as a `RUST_LOG`-style filter (default `info,sqlx=warn`); `RUST_LOG`, when set, overrides it |
| `[log]` | `format` | Console lines as `text` (default) or `json` |
| `[log]` | `file` | Also append JSON lines here for a log shipper (Loki via `deploy/`, Datadog, Vector); unset = no file |

## Strategies

Strategies implement one trait and register themselves; there is no central
list to edit. The config's `strategy.name` picks one, and `strategy.params`
is deserialized into that strategy's own typed struct.

| Name | What it does |
|---|---|
| `atr_breakout` | One coin, long or flat. Buys when the close is more than `entry_mult` average true ranges (ATR) above its `period`-bar average, sells when it falls `exit_mult` ATRs below the highest high of those bars. ATR sizes both thresholds to recent volatility, so noise alone crosses neither. Bets breakouts become trends; each false breakout loses about (`entry_mult` + `exit_mult`) ATRs plus costs. |
| `avwap` | One coin, long or flat. Holds while the close is above its anchored VWAP (the exact average price of all trading since the start of the day, week or month, or since a recent swing low or high), cash below. |
| `bollinger_reversion` | One coin. Buys when the close falls below the lower Bollinger band (`k` standard deviations under the `period` mean), sells once it is back above the mean. Like `rsi_reversion` it bets on ranges and holds a long way down in a downtrend (no stop); the band widens with volatility. |
| `buy_and_hold` | The benchmark. Buys one coin once with a fixed quote amount on its first candle, then holds forever. A strategy that can't beat it on the same coin after costs has no edge. |
| `dca` | Dollar-cost averaging. Buys a fixed quote amount of one coin once per UTC hour, day, week or month (optionally at most `max_buys` times) and holds. No prediction: spreading the entry removes the risk of buying everything at a top, not the coin's direction; it keeps buying all the way down a decline. Each buy pays a fee and slippage. |
| `rebalance` | Holds fixed weights of a stated capital (for example half BTC, half USDT, or several coins) and trades every coin back to its target once any weight drifts more than `band`. Sells some of what rose, buys some of what fell, so it earns from swings that come back without predicting direction; trails holding in a one-way trend, and pays fee and slippage on each rebalance. |
| `risk_parity` | Several coins, each weighted by the inverse of its recent volatility (`exposure` of a stated capital; the rest cash), traded back when a weight drifts past `band`. Each coin carries about the same share of the swings, so the portfolio isn't just a bet on its wildest coin. Predicts no returns; ignores correlation (high between coins); holds less of a volatile coin in its rallies and trails holding the winner. |
| `ratio_hop` | Holds one coin of a set and rotates `A → USDT → B` only when the post-fee estimate of B's units beats the units of B last held, so unit counts only ratchet up. Includes a freefall guard against rotating into a collapsing coin. Maximizes units, not value. |
| `donchian_breakout` | One coin. Buys when the close breaks above the highest high of the previous `channel_period` candles, sells when it breaks below their lowest low. Bets breakouts continue; whipsaws in ranges. |
| `funding_carry` | Cash-and-carry on perpetual funding: long Binance spot, short the same quantity of its USDⓈ-M perpetual while the week's funding annualizes above `enter_apr`; closed below `exit_apr`, or when the price rises `max_rise` over the short's entry (before liquidation). Market-neutral; earns funding, pays four fees a round trip. **Backtest only** (`backtest --perp-symbol`): a run trades one venue. BTC 4h, 2022 to Nov 2026, 1,000 spot + 500 futures at 2x: 1,500 → 1,601 (max drawdown 1.1%). The funding itself paid 7.2% a year of notional, but every rally exit leaves the short's loss in the futures wallet and the spot gain in the spot wallet, so the hedge shrinks. `transfer = true` moves cash between the wallets before each entry (backtest): 1,677 (1,688 uncapped), still under T-bills' 1,818. |
| `funding_spread` | Several perpetuals (USDⓈ-M). Sums each coin's funding rates over the last `window_hours`; shorts the `k` whose longs paid the most and longs the `k` that paid the least, each at `capital` / 2k, so it collects the funding spread with the market's direction mostly cancelled. `rebalance_bars` ranks only every n bars (epoch-aligned). Funding isn't replayed before a run starts: the first decisions rank on the settlements seen so far. Flips close reduce-only first. Measured on 24 Binance perps (walk-forward 2023 to Sep 2026): picks +146% against +57% for holding them; on 22 Hyperliquid perps the picks lost 36% (Sep 2025 to Dec 2026) and 15 of 18 settings lost money over two years. Every run collected funding; price (short the crowded winners) decides the sign and depends on the coin list. Not robust; edge unverified. |
| `dual_ma_cross` | One coin, long or flat. Holds while the fast moving average is above the slow one, cash otherwise. A quicker variant of `sma_trend`; whipsaws in ranges. |
| `grid` | One coin, spot grid. Splits a price range into levels, buys a fixed quote amount at each level and sells that lot one level up, so each round trip earns one step minus two fees (a grid whose step doesn't cover them is refused). Bets on prices oscillating in the range; falling, it ends holding every level below cost (optional `stop_price` sells all and stops), rising, it sells out. |
| `macd_cross` | One coin, long or flat. Holds while the MACD line (fast EMA minus slow EMA) is above its signal line, cash otherwise. Turns earlier than `dual_ma_cross`, so it whipsaws more in ranges and still lags turns. |
| `momentum_rotation` | Several coins. Holds the coin with the best return over the last `lookback` bars while that return beats `min_momentum`, and goes fully to cash when none does. Bets that recent winners keep winning; fails on sharp reversals. |
| `long_short_momentum` | Several coins that can be shorted (USDⓈ-M perpetuals). Ranks them by return over `lookback` bars, goes long the best `k` and short the worst `k`, each at `capital` / 2k, so the market's direction mostly cancels and it earns the spread between winners and losers. `rebalance_bars` ranks only every n bars (epoch-aligned); `direction = "reversal"` turns the ranking over (long the worst, short the best; measured on 24 perps 2022–2026: lost before costs, walk-forward picks −94% after them). Flips close reduce-only first. Measured on 10 perps, 4h, 2022–2026: deciding every bar it made +157% before costs and −5% after (8,961 fills); walk-forward with daily or weekly rebalancing, the picks chained +88% out of sample against +26% for the median parameters. The coins are today's survivors, which flatters it; edge unverified live. |
| `top_k_momentum` | Several coins. Ranks them by return over `lookback` bars and holds the best `k` that beat `min_momentum`, each at 1/k of a stated capital (an empty slot stays cash), rotating as the ranking changes. `momentum_rotation` with k slots: less riding on one coin's reversal, more trades. Optional overlays: a trend filter (`trend_period`: held only above its SMA, else that slot is cash), several lookbacks averaged (`lookbacks`), inverse-volatility weights (`weighting = "inverse_vol"`), and a rebalance schedule (`rebalance_every`) with a trailing stop between rebalances (`trail_pct`). Fails on sharp reversals and churning leadership; coins picked with hindsight flatter any backtest. |
| `pair_reversion` | Two coins. Holds whichever is cheap relative to the other: when their price ratio sits more than `entry_z` standard deviations from its `period` mean, switches all of capital into the cheap one (sell, then buy with the proceeds), else keeps what it holds. Bets the ratio mean-reverts; loses when it trends (ETH/BTC through 2022–2025). Spot can't short, so it is always exposed to the pair's common move; each switch is a round trip of costs. |
| `rsi_reversion` | One coin. Buys when RSI falls below `oversold`, sells when it rises above `overbought`. Bets on ranging markets; in a sustained downtrend it catches falling knives and holds them down. Optional `trend_period` buys dips only while the close is above its moving average (pullbacks in an uptrend); it filters entries, not exits. Included partly as the counterexample to the trend filters. |
| `stochastic` | One coin. Buys when the stochastic oscillator's %K crosses above %D while below `oversold`, sells when it crosses below while above `overbought`. A turn from the extreme of the recent range: mean reversion like `rsi_reversion`, with the same falling-knife risk (no stop); trades rarely. |
| `sma_long_short` | One coin, `sma_trend` both ways: long above the moving average, short below it on a USDⓈ-M perpetual (backtest), flat below it on spot. Fixed notional per entry; a flip closes first (reduce-only) and opens the other side at the next decision, so a refused order never leaves a losing position open. Pays whipsaws and funding on both sides. |
| `sma_trend` | One coin, long or flat. Holds while the close is above its simple moving average (with an optional dead zone), and sits in cash otherwise. v1 spot can't short, so cash is the defensive position. Each entry is `quote_amount`; `reinvest = true` adds the coin's realized P&L to it, so gains compound and a loss shrinks the next entry instead of making it unaffordable. |
| `ichimoku` | One coin. Buys when the close is above the Ichimoku cloud and Tenkan is above Kijun; sells when the close drops below the cloud. The cloud uses spans computed `displacement` bars back, as charts plot them: only past data. Few trades, late in and late out; a wide cloud gives back much of a move. |
| `supertrend` | One coin, long or flat on the SuperTrend: bands `mult` ATRs around the bar's midpoint that only ratchet toward price, flipping when a close breaks through. Long while it says up. A trend rule with an ATR trailing stop: fewer whipsaws than an average cross, but gives back up to `mult` ATRs at every turn. |
| `trailing_stop` | One coin. Buys on the first candle, sells once the close falls `trail_pct` below the highest close since entry, buys back once it rises `reentry_pct` above the lowest close since the exit. The simplest drawdown cap; in chop it sells near lows and buys back higher (a round trip each time), and a fast crash fills at the next open, past the stop. |
| `tsmom_long_short` | Time-series momentum both ways, as the published research tested it. Each coin: long while its return over `lookback` bars is positive, short while negative (flat on spot), sized for `target_vol`. A flip closes first (reduce-only) and opens the other side at the next decision, so a refused order never leaves a losing position stuck. Binance BTC perpetual, 4h, 2022 to July 2026, 2x: 1,000 → 2,136 (drawdown 38%) against buy-and-hold's 997 (65%); it earned in 2022 (1,097 against 369) and trailed in the 2023–2026 rise (2,038 against 2,852). One coin, one path, edge unverified. |
| `turn_of_month` | One instrument, held over the turn of each month (bars closing in the month's last `enter_days` days, through the new month's `hold_bars`-th bar), cash otherwise. A documented equity calendar effect, not a forecast; few trades. On eToro SPY 2020–2026 it made +27% against buy-and-hold's +126% (dividends included), with a 9% drawdown against 30%: in the market about a quarter of the time, it earned about that share. |
| `tsmom` | Time-series momentum (Moskowitz, Ooi and Pedersen), long-only. Each coin on its own: held while its return over `lookback` bars is positive, at `target_vol` divided by its annualized volatility (capped, each coin at most 1/N of capital), out otherwise. Bets trends persist and cuts size when swings widen; loses in chop (each false signal is a round trip), lags turns by up to `lookback` bars, and trades as volatility moves the weight. |
| `vol_target` | One coin, held at a weight of a stated capital that aims at a target volatility: `target_vol` divided by the coin's recent annualized volatility, capped at `max_weight`. Holds more when calm, less in wide swings, which cuts most of the drawdown that comes with them; predicts no returns, trades as volatility moves the weight, and buys back late after a crash. |
| `volatility_breakout` | Larry Williams' volatility breakout, one coin. After each closed bar a buy stop sits `k` times that bar's high-low range above its close; if the next bar trades through it the coin is bought there and sold at that bar's close. The first built-in to use stop orders. Bets a move bigger than a fraction of the last range keeps going within the bar; pays two taker fees and two slippages per one-bar trade. |

Each strategy's module docs and parameter fields document its parameters.

**Adding your own strategy.** Two ways:

- **A script** (no Rust, no rebuild): write a Rhai file and point a config
  at it, below. The console edits, checks and backtests scripts.
  Guide: [doc/scripting.md](doc/scripting.md).
- **A built-in** (Rust, compiled in): a file under
  `crates/strategy/src/builtin/` that implements `Strategy` and registers
  itself with `inventory::submit!`, plus an example config, tests and docs.
  Guide: [doc/builtin-strategies.md](doc/builtin-strategies.md).

Either way it runs in backtests, paper and live with no other changes.

A strategy's only window to the world is its `Context`: positions, recent
candles, open orders, params, and a way to submit signals. It never touches
the broker, the network or the database.

### Script strategies (Rhai, Lua)

A strategy can also be a [Rhai](https://rhai.rs) or a
[Lua 5.4](https://www.lua.org) script, loaded at startup, with no Rust and
no recompiling. Release binaries and the container include both; from
source, build with `--features rhai` and/or `--features lua`.

The full script API, a worked example and a checklist for vetting a
script are in [doc/scripting.md](doc/scripting.md).

```toml
[strategy]
name = "rhai"
[strategy.params]
script = "strategies/sma_trend.rhai"   # relative to the working directory
coin = "BTCUSDT"               # the rest are the script's own params
sma_period = 50
quote_amount = "1000"
fee = "0.001"
slippage_bps = "5"
```

```rhai
fn on_candle(ctx, c) {
    let hist = ctx.history(c.instrument, 2);   // only the newest 2 bars
    if hist.len() < 2 { return; }
    let rising = c.close > hist[0].close;
    if rising && ctx.position(c.instrument).is_flat {
        return market_buy_quote(c.instrument, 100.0);
    }
}
```

The script defines whichever hooks it needs (`on_start`, `on_candle`,
`on_fill`, `on_order`, `on_rejected`, `check_params`, `restore`) and returns
signals from them. The same rules hold as for compiled strategies:

- **Exact money.** Scripts have no floats: `0.001` is an exact decimal.
- **Sandboxed.** No files, network, clock or randomness, and a budget of
  1,000,000 operations per call.
- **A script error stops the run.** The bot never keeps trading on a
  broken strategy.
- **State survives restarts.** It is kept in `this` and is only restored
  into the same script.

`strategies/sma_trend.rhai` is a port of `sma_trend`. A test requires
identical fills to the built-in, and a 2021–2026 daily BTC backtest gives the
same report. Scripts are slower: in a release build, six months of 1-minute
bars take about 12 s against 3 s for the built-in (about 35 µs a bar). Ask
for the bars you need with `ctx.history(id, n)` rather than the whole
history. That is fine for candle intervals, but don't expect native speed.

Scripts can also read market-wide series (VIX, the S&P 500, the
high-yield spread) with `ctx.indicator("vix")`, each visible only from
when it was published. `strategies/regime_trend.rhai` gates `sma_trend`
on them. `backtest --indicators vix,sp500` replays them, each known once
its source has published it (1 to 7 days after the day it describes)
([Market indicators](#market-indicators)). A series not cached yet is
downloaded on first use; one already cached is never refreshed by a
backtest, so reruns stay offline and repeatable (`fetch-macro` updates
it). A run gets them from
`[indicators] series` in its config, by the same rule
([doc/scripting.md](doc/scripting.md#market-wide-series)).
The full API is documented in `crates/strategy/src/script/rhai.rs`.

**Lua.** The same API in Lua (`name = "lua"`, `strategies/sma_trend.lua`,
also tested to the built-in's exact fills and through a restart). Lua's
numbers are binary floats, so money is a decimal: `dec("0.001")`, exact in
arithmetic and comparisons; a float literal in the script refuses it, and
a float made at run time (`/` between integers) stops the run where it
reaches money or state. Methods take `:` (`ctx:history(id, n)`,
`inst:round_qty(q)`), state lives in the global table `state`, and
`error(..)` refuses. On the benchmark above it is slower than Rhai (24 s
against 17 s; the built-in 2.5 s, 2026-12-07). The console edits Rhai
scripts only. See [doc/scripting.md](doc/scripting.md#lua).

## Backtesting

```sh
cargo run -p cli -- fetch-data --symbol BTCUSDT,ETHUSDT --interval 1h --from 2024-01-01
cargo run -p cli -- backtest --strategy ratio_hop --params p.toml \
    --symbol BTCUSDT,ETHUSDT --from 2024-01-01 --to 2024-06-01 --slippage-bps 5
```

`fetch-data` downloads closed candles and instrument filters from Binance's
public market-data host into `data/` (gitignored), and fetches only the
ranges it doesn't have yet. `--slippage-bps` is required and has no
default: a market order never fills at the price the decision saw.
On a thin market, `--max-volume-share 0.1` lets an order fill only on a
bar where it is at most 10% of the volume traded. A bigger order waits
for a bar that can take it, and an IOC expires; fills are never partial.
Measured on the cached data, an order of $1,000 is more than 10% of the
bar on 20% of MAX BTCUSDT 1h bars and 8% of Binance's SPYUSDT perp 15m
bars, but on no Binance spot crypto bar of 1h or longer. sma_trend on MAX
BTCUSDT 1h (2024 to Nov 2026, $1,000 entries) ends at 2,922.65 capped
vs 2,902.44 uncapped: the timing moves, the verdict doesn't.
Like a live run, a backtest first replays the last `--history-len` bars
(default 500) before `--from` as warm-up, so its first decision sees a full
history; fetch from earlier than `--from` to have them (it warns if they
aren't cached).

Delistings are replayed without hindsight. Announced ones come from
`config/delistings/binance.toml` (announcement time, delisting time,
source) and reach the strategy when they were announced; the engine sells
before the delisting as it would live. A series that just stops (a halt
nobody announced, like LUNA's or FTT's in 2022), or a gap longer than
`--max-gap-hours` (48), is cut there with no notice: what was held stays
at its last price, as it did for real holders. A symbol the venue later
reused for another coin is never spliced onto the first.

### Tuning without fooling yourself: `sweep`

Pick a strategy's parameters by backtesting them on the same period and
the best result measures the fit to that past, not the strategy. `sweep`
tests a parameter grid walk-forward: on each train window it backtests
every combination and picks the best; it then scores only that pick on the
window right after, which the pick never saw. Windows advance by the test
length. The grid is the params file plus a `[sweep]` table:

```toml
coin = "BTCUSDT"
quote_amount = "900"
fee = "0.001"
slippage_bps = "5"
[sweep]                      # every combination: 4 × 3 = 12
sma_period = [20, 50, 100, 200]
band_pct = ["0", "0.01", "0.03"]
```

```sh
cargo run -p cli -- sweep --strategy sma_trend --params grid.toml --symbol BTCUSDT \
    --interval 4h --from 2022-01-01 --to 2026-11-01 --slippage-bps 5 \
    --train-days 365 --test-days 90 [--objective sharpe|return|calmar]
```

It takes every `backtest` flag. The report lists each window's pick, its
train score, and its test return and drawdown next to the *median*
combination's test return, then the out-of-sample results chained. If
the pick doesn't beat the median, choosing parameters added nothing over
choosing at random. The run above (measured 2026-11-23, model output):
the picks chained to +106%, the median combination to +110%, and the
picks' mean return fell from +38.5% on train windows to +7.0% on test
windows. sma_trend's parameters, tuned on the past year, don't carry
forward. Each window is its own backtest from `--initial-cash`: a holding
is marked at the window's last close, not sold, so the chained figure
approximates one continuous run. At most `--max-combos` (200)
combinations: each costs two backtests per window, and more of them make
a lucky fit likelier.

Each window also shows the pick's *deflated Sharpe ratio* (DSR, Bailey &
López de Prado, "The Deflated Sharpe Ratio", Journal of Portfolio
Management, 2014). The best of many combinations has a good Sharpe even
when none of them has an edge. The DSR is the probability that the
pick's train Sharpe beats what the best of that many luck-only trials
would show, given how far the combinations' Sharpes spread, how many bars
the window has, and how skewed and fat-tailed the pick's returns are. The
summary counts the windows whose pick clears 0.95; below that, the pick
can't be told from luck at 95% confidence. The grid's combinations are
similar to each other, not independent, so the count of trials is
overstated and the DSR errs low. It is a statistic for you to read,
computed in binary floating point, and never used in a decision.

Everything measured so far, kept whether or not it worked (none has
shown an edge after costs yet), is on the project page's
[Results](https://sc0vu.github.io/trade-bot/results.html) tab, each with
its benchmark, costs and the commands to reproduce it. The data is
`site/results.json`; a test parses every command with this binary and
builds every strategy with its params, so an entry can't rot silently.
Scripts behind results no example covers are in `research/`.

`--earn-ratio 0.1` holds 10% of the cash back, as a live run sweeping that
share into Binance Simple Earn would (a strategy sees the same refusals);
`--earn-apr 0.04` values its interest at an assumed 4% a year. Binance's
rates change daily and their history isn't published, so the report
labels the figure as an assumption.

`--venue max` does the same against MAX (MaiCoin): `max:BTCUSDT`,
`max:BTCTWD` and the other MAX markets, from 1m bars up (MAX has no 1s
klines). Without `--fee` it charges MAX's VIP 0 rates, 0.08% maker and
0.16% taker (read by `fetch-data` from MAX's keyless
`/api/v2/vip_levels/0` on 2026-12-21); pass `--fee` for a higher level or
the MAX-token discount. Expect more slippage than on Binance: MAX's USDT
books are thin. MAX's REST klines carry no
quote volume, so it is estimated from the bar's prices.

```sh
cargo run -p cli -- fetch-data --venue max --symbol BTCTWD --interval 1h --from 2024-01-01
cargo run -p cli -- backtest --venue max --strategy sma_trend --params p.toml \
    --symbol BTCTWD --from 2024-01-01 --to 2026-10-01 --slippage-bps 20
```

`--venue binance-us` does the same against Binance.US (`binance-us:BTCUSD`,
`binance-us:BTCUSDT`), the separate exchange for US residents: Binance's
spot API on `api.binance.us`, no key needed for data. Without `--fee` it
charges 0% maker and 0.02% taker, the rates Binance.US announced on
2026-04-22; that figure comes from press reports, not from the venue (its
fee endpoint needs a key), so pass `--fee` if yours differ. Its books are
far thinner than Binance's (BTCUSDT traded about 300 BTC a day in December
2026; a third of SOLUSD's 1m bars had no trade), so consider
`--max-volume-share`. Its USD pairs stopped trading from 2023-07-14 to
2025-02-19: a backtest across that gap cuts the coin as delisted.

```sh
cargo run -p cli -- fetch-data --venue binance-us --symbol BTCUSD --interval 1d --from 2025-02-20
cargo run -p cli -- backtest --venue binance-us --strategy sma_trend --params p.toml \
    --symbol BTCUSD --interval 1d --from 2025-03-01 --to 2026-12-01 --slippage-bps 10
```

`--venue okx` reads OKX spot (`okx:BTCUSDT` = its pair `BTC-USDT`),
keyless: filters from `/api/v5/public/instruments`, candles 300 to a
request (`/market/candles` for the newest 1,400 bars, `/market/history-candles`
before), quote volume exact. Day bars are OKX's UTC days (`1Dutc`; its
plain `1D` opens at midnight Hong Kong time). 1s bars go back three months
only. OKX publishes no minimum order value for spot, only a minimum size,
so none is checked locally. Without `--fee` a backtest charges the
Regular-user spot rate, 0.08% maker and 0.1% taker, read from okx.com's
fee page on 2026-12-23 (unverified: the account's own rate needs a key;
OKX US charges more), in the received asset as OKX does.

```sh
cargo run -p cli -- fetch-data --venue okx --symbol BTCUSDT --interval 1d --from 2025-01-01
cargo run -p cli -- backtest --venue okx --strategy sma_trend --params p.toml \
    --symbol BTCUSDT --interval 1d --from 2025-03-01 --to 2026-12-01 --slippage-bps 5
```

`--venue bybit` reads Bybit spot (`bybit:BTCUSDT`), keyless: filters from
`/v5/market/instruments-info` (tick `tickSize`, lot `basePrecision`, minimum
order value `minOrderAmt`; Bybit no longer checks `minOrderQty`), candles
1,000 to a request from `/v5/market/kline`, quote volume (`turnover`) exact.
Bybit's REST rows carry no "closed" flag and the newest is the bar still
forming, so a bar is kept only once Bybit's own clock (the reply's `time`)
is past its close. Day bars are UTC days. No 1s bars. Without `--fee` a
backtest charges what `fetch-data` cached: the VIP 0 rate Bybit's help
center publishes for the pair's class (read 2026-12-24; unverified, the
account's own rate needs a key): 0.1% maker and taker on crypto pairs,
0.15% / 0.2% on fiat pairs (EUR, USD, ...), 0.2% on Adventure Zone and
xStocks pairs, in the received asset as Bybit charges it.

```sh
cargo run -p cli -- fetch-data --venue bybit --symbol BTCUSDT --interval 1d --from 2025-01-01
cargo run -p cli -- backtest --venue bybit --strategy sma_trend --params p.toml \
    --symbol BTCUSDT --interval 1d --from 2025-03-01 --to 2026-12-01 --slippage-bps 5
```

`--venue alpaca` reads US stocks from Alpaca (`alpaca:AAPL`). Even its free
bars need a key: set `ALPACA_API_KEY_ID` and `ALPACA_API_SECRET_KEY` (a free
paper account's key will do; `--alpaca-account live` if the key is a live
account's, whose trading host serves the asset filters). Bars are always
Alpaca's IEX feed (the only real-time feed of its free plan, so a paper run
sees the same source) and always unadjusted (`adjustment=raw`): an adjusted
history is rewritten with splits and dividends that came later, and live
bars are raw. Splits and dividends are replayed from
`config/splits/alpaca.toml` (the same ten US splits as eToro's list, cut at
20:00 New York, the end of after-hours) and `config/dividends/alpaca.toml`
(SPY and QQQ only: any other stock is warned about, add its dividends
there). Prices are read exactly from Alpaca's JSON numbers; quote volume is
Alpaca's volume-weighted price times the shares. Filters follow Alpaca's
published rules, not per-stock fields: a one-cent tick (Alpaca allows 4
decimals under $1; the cent is stricter), fractionable stocks to 9 decimals
from $1, others whole shares. Day bars run midnight to midnight New York
time; extended-hours trades are in the bars. No 1s bars. Without `--fee` a
backtest charges nothing (Alpaca takes no commission on stocks); the FINRA
trading activity fee and CAT fee on sells are not modelled. A stock sale
settles T+1, but proceeds are spendable at once, as in Alpaca's margin
accounts. Series are cut as delisted after 120 h of silence, as on eToro.
IEX is a small share of US volume, so `--max-volume-share` is strict.
Never run against Alpaca by this project (no key at hand): tested on canned
replies only.

```sh
cargo run -p cli -- fetch-data --venue alpaca --symbol SPY,AAPL --interval 1d --from 2020-01-01
cargo run -p cli -- backtest --venue alpaca --strategy sma_trend --params p.toml \
    --symbol SPY --interval 1d --from 2021-01-01 --to 2026-12-01 --slippage-bps 2
```

`--venue revolut-x` reads Revolut X, Revolut's crypto exchange
(`revolut-x:BTCUSD` = its pair `BTC/USD`). Unlike the others, even its
candles need a key: create one in Revolut X (an Ed25519 key pair; the
API key is 64 characters) and set `REVOLUT_X_API_KEY` plus
`REVOLUT_X_PRIVATE_KEY`, either the PEM file's text or its base64 body
on one line. `fetch-data` records your account's fee tier (maker and
taker, by 30-day volume), so a backtest without `--fee` charges that.
Its candles come 100 to a request (the reference gives two different
caps; the smaller is used), and an hour with no trade is a bar at the
mid price with volume 0. Runs (paper or orders) are not built yet.

**Not yet run with a real key.** Checked on 2026-12-21: signing matches
OpenSSL's Ed25519, and the real host accepted the request's form and
refused a made-up key ("Unable to resolve API key"). With your key,
`cargo test -p exchange live_revolut_x -- --ignored --nocapture` prints
the fee tier, BTC/USD's filters and a 100-hour fetch: run it first. The
price step is read from `quote_step`; the reference's wording leaves
that open. The fee is charged on the received asset, as on Binance,
until a real fill shows which currency Revolut X uses.

```sh
export REVOLUT_X_API_KEY=... REVOLUT_X_PRIVATE_KEY="$(cat private.pem)"
cargo run -p cli -- fetch-data --venue revolut-x --symbol BTCUSD --interval 1h --from 2026-01-01
cargo run -p cli -- backtest --venue revolut-x --strategy sma_trend --params p.toml \
    --symbol BTCUSD --from 2026-02-01 --to 2026-12-01 --slippage-bps 10
```

Before it runs, a backtest warns about any bar whose price moved more
than 30% from the previous close or within the bar (warm-up included):
usually a split the history doesn't adjust for (eToro's isn't) or a bad
print. Nothing is corrected, since real crashes move that much too, so
check the series or pick a window without it.

### Splits and dividends

Stock splits are replayed from `config/splits/<venue>.toml` (`--splits`
for another file; eToro's list is committed): at each split the
position's units multiply by the ratio (cost unchanged), the strategy's
open orders on the stock are cancelled, and its price history before the
split is put on the new scale, so indicators see no crash that never
happened. A note names each split replayed. A split the list doesn't have
reads as a crash: add it.

eToro's bars are not dividend-adjusted either (checked against Nasdaq's
closes on MSFT and AAPL): on each ex-date the price drops by the
dividend. `fetch-data --venue etoro` also caches each stock's dividends
as eToro lists them (scaled back by the split list; they match Nasdaq's
records). Stock dividends start in 2020, although eToro lists them from
2010: eToro states each amount on today's share count, and turning an
older one back needs every split since, while the split list only goes
back to 2020 (AAPL's 2013 dividend would come out 7 times too small
without its 2014 split). A stock backtest starting before 2020 warns that
earlier dividends aren't replayed; listing the older splits in
`config/splits/etoro.toml` and lowering the start (`LIST_FROM` in
`crates/cli/src/dividends.rs`) would lift it. eToro lists none for ETFs: SPY's and QQQ's (issuer
and Nasdaq records, from 2019) are committed in `config/dividends/etoro.toml`;
add others there. A backtest replays both (`--dividends` for
one other file instead): whoever holds through the day before
the ex-date gets it, a long net of the tax withheld (`--dividend-tax`,
default 0.3, eToro's rate without a treaty), a short pays it gross. The
report shows the total. Without the list a short is credited every
ex-date drop and a long misses every payment, so the run warns; a list
that starts after `--from` warns too.

Who books a cash dividend, per kind of run (a long receives it net of the
tax withheld, a short pays it gross):

| Run | Dividends booked? | List used |
|---|---|---|
| Backtest (`--venue etoro`, `--venue etoro --cfd`, `--venue alpaca`) | Yes: broker position and cash, and a "dividends" line in the report | `config/dividends/<venue>.toml` + lists `fetch-data` cached (`--dividends` replaces both); tax `--dividend-tax` |
| eToro CFD local paper (`[etoro] cfd = true` + `[paper]`) | Yes, by the local broker (position and wallet, eToro's "cash available"), once eToro lists it (after the ex-date) | committed file + eToro's list, read hourly; tax `[etoro] dividend_tax` |
| Alpaca local paper | Yes, by the local broker | `config/dividends/alpaca.toml` (SPY, QQQ; built in); tax `[alpaca] dividend_tax` |
| eToro account runs (real asset, or `cfd_fills = "venue"`; demo or real) | **No.** The feed delivers the event, but the bot's broker and books ignore it; eToro credits (or charges) the account itself | — |
| Crypto venues (Binance, OKX, MAX, Bybit, Hyperliquid, …) | Not applicable | — |

A persisted paper run (`[paper] persist = true`) stores each booked
dividend with its books.

eToro runs use the same list (built into the binary; the source tree's
file wins when present, and `[etoro] splits_file` adds one announced
since the release). The split reaches the strategy in time, exactly as in
a backtest, and the books multiply the holding once (a run that starts
after a split books it first). For seven days around a split, a holding
that differs from the account by exactly its ratio is not an error,
because eToro adjusts the units at a moment of its own.

### Perpetual futures (USDⓈ-M: backtest and paper)

`--venue binance-usdm` backtests Binance USDⓈ-M linear perpetuals
(`binance-usdm:BTCUSDT`, separate from the spot pair). `fetch-data` also
caches the funding history, the symbol's liquidation clearance fee and,
when `BINANCE_API_KEY` / `BINANCE_API_SECRET` are set, your account's
margin brackets (a signed call; `--brackets-from demo|testnet|live`
names the host your key belongs to, default demo). The backtest refuses
to run without brackets rather than guess them, and without `--fee`:
Binance tells the futures fee only to a signed request.

Binance's stock, ETF and commodity perpetuals (`TRADIFI_PERPETUAL`:
`binance-usdm:SPYUSDT`, `AAPLUSDT`, `QQQUSDT`, `XAUUSDT`, about 250) load
the same way. They trade 24/7, weekends included, and pay funding every
8 hours; history starts in April 2026. On the demo account they cost
0.04% taker and 0 maker. Holding SPYUSDT only from the US close to
the next open (April to December 2026) made +18.0% before costs against
+11.2% for holding throughout; after taker fees and funding, +4.7%. QQQ:
+20.1% → +4.2% against +11.9%. Only maker fills at zero fee would keep
the gap, and 173 nights are weak evidence (t ≈ 2 for SPY, 1.3 for QQQ):
no edge shown.

```sh
cargo run -p cli -- fetch-data --venue binance-usdm --symbol BTCUSDT --from 2026-01-01
cargo run -p cli -- backtest --venue binance-usdm --strategy buy_and_hold --params p.toml \
    --symbol BTCUSDT --from 2026-02-01 --to 2026-08-01 --fee 0.0005 --slippage-bps 2 \
    --leverage 3 --margin isolated
```

Positions are signed, fees are paid in USDT, and margin is moved, not
spent: `--leverage` sets how much of the wallet a position ties up
(refused above what the brackets allow at that size), funding is paid or
received every settlement, and a position whose liquidation price the
bar's low (long) or high (short) reaches is closed there, losing its
margin. Liquidation is checked on the venue's mark price, as Binance does:
`fetch-data` caches the mark-price bars and the backtest replays them (a
paper run fetches each bar's); without them the trade bar's range stands
in, a cautious reading, with a warning. Funding records from before about
2023 carry no mark, so the bar's price values those. A quote
budget is the position's notional: at 1x, leave room for the fee.

`run --paper` with `exchange.venue = "binance-usdm"` forward-tests the
same model on live data: Binance's futures klines and funding
settlements, the local perp broker filling at the next bar's open with
the `[paper]` costs and the `[perp]` leverage and margin mode. Nothing is
sent to Binance but data requests; the margin brackets are read from your
account (`[perp] brackets_from` names the network your key belongs to). The
wallet lives in memory, so every run starts flat, unless `[paper] persist`
keeps it on disk (see "Paper books on disk"). See
`config/examples/sma_long_short.toml`. One symbol can trade at other terms
than the rest: `[perp.symbols.ETHUSDT]` with `leverage` and/or `margin`
(paper and venue runs; isolated and cross symbols share the wallet, and a
cross symbol's liquidation price counts the wallet without the isolated
margins). Backtests take one `--leverage` / `--margin` for all.

`[perp] fills = "venue"` sends the orders to `exchange.network`'s futures
exchange instead: `--paper` on testnet or demo (fake money), real money only
with the same three locks as spot. At start the bot checks the account is
in one-way mode with single-asset margin (it refuses Multi-Assets mode
and never switches either), sets each symbol's margin type and
leverage, and reconciles its books (`data/<network>-usdm.db`). Binance is
the truth for the position: every bar the bot compares it with its books,
and adopts trades it didn't place (a liquidation, auto-deleverage or a
manual trade) so the two agree; a difference no trade explains stops the
run. Give the bot its symbols to itself. A strategy can move margin into
or out of an isolated position (`Signal::AdjustMargin`, Rhai/Lua
`adjust_margin(id, delta)`); the paper broker lets a removal go only while
margin plus unrealized P&L stays at least the initial margin at the mark,
and never more than the position's margin holds (Binance publishes no
rule; that is what its demo allowed); with venue fills it is sent to Binance
(`positionMargin`), which decides. Stop orders go through Binance's
algo-order service and trigger on the last price, as in the backtest. Turn
off BNB fee burn (a BNB fee can't be valued exactly). On exit it cancels
its open orders, but positions stay open on Binance, where they can still
be liquidated.

The report gives final equity, realized P&L, lowest cash, maximum drawdown,
fill and closed-trade counts, win rate, Sharpe and Sortino ratios, time in
the market, fees paid and rejected signals, all as exact decimals. It also
gives CAGR (compound yearly growth over 365.25-day years; none for runs
shorter than 90 days, where compounding would turn luck into a headline),
Calmar (CAGR over max drawdown), the longest drawdown in days (from a peak
until equity regains it, or to the end), profit factor (gross gains over
gross losses of closed trades), expectancy (mean realized P&L per closed
trade) and turnover (everything bought and sold, over mean equity, per
year: 2× means the account's value went in and out once a year), plus
one-day VaR and CVaR at 95% (historical, from daily equity: the loss the
worst 5% of days reached, and their average; none under 20 daily returns;
past days, not a forecast). CAGR and
Calmar take a root, so they are approximations for display, never used
in a decision. Sharpe
is measured over a zero rate. `--risk-free tbill_3m` adds Sharpe over the
3-month T-bill rate, which is what cash earned instead (about 5% in
2023–24). That shows whether a strategy beat simply holding bills, and not
only whether it beat zero. `--cash-interest tbill_3m` goes further and
credits uninvested cash with that rate (`--cash-share 0.5` for half of
it): a trend rule out of the market earns something while it waits.
It is an assumption, labelled in the report: whether your broker pays
interest on a balance, and how much, isn't measured. Spot only. On SPY
2019–2026 the full rate lifts sma_trend from +65% to +81% and holding
from +190% to +194%, so trend still trails holding by a wide margin.

`--benchmark BTCUSDT` also backtests buy-and-hold of that symbol (cached on
the same venue) with the same cash, fees, slippage and period, prints its
report after the strategy's, and the strategy's beta and correlation to it,
as the console does. It buys once with 99% of the cash; a strategy that
deploys only part of it (`quote_amount = "1000"` of 3,000) should be
compared at the same exposure: `--benchmark-amount 1000`. On a perpetual
venue the benchmark keeps the run's `--leverage` unless
`--benchmark-leverage 1` holds it unleveraged (a 2x hold can be
liquidated in a crash a 1x hold rides out). The console's benchmark row
has the amount field.

How much of a result is luck of the path? `--bootstrap 1000` resamples
the run's per-step equity returns 1,000 times in blocks (a stationary
block bootstrap, Politis & Romano 1994: blocks of random length, √n steps
on average, so volatile spells and trends stay together) and prints the
5th to 95th percentile of total return, Sharpe and max drawdown over the
resamples, as `+2120.71% (5–95%: +149.95% to +20808.14%)` (sma_trend 50 on BTC daily, 2020 to November 2026). With
`--benchmark` it also resamples the difference to holding, step by step on
the close times both have, so a market move common to both cancels out:
a difference whose range straddles zero isn't distinguishable from
holding. The seed is fixed, so a rerun prints the same ranges. These are
statistics for reading, computed in floating point, never money or an
input to a decision; and they only reshuffle returns the run saw, so a
market it never met is outside every range. The console has the same
field.

Every backtest also prints the *probabilistic Sharpe ratio* (PSR, Bailey &
López de Prado, "The Sharpe Ratio Efficient Frontier", 2012): the
probability that the true Sharpe is above zero, given how many returns
the run has and how skewed and fat-tailed they are, and the *minimum track
record*, the number of steps (and calendar days at the run's step length)
the same Sharpe would need for 95% confidence. sma_trend 50 on BTC daily,
2020 to November 2026: PSR 0.9998, minimum 564 days, the run has 2,525.
Both treat returns as independent; a trend follower's are not quite, so
read them as optimistic.

`--cost-sweep` (with `--benchmark`) asks how much cost the edge survives:
it reruns the strategy and the benchmark with every fee and slippage × 0,
0.5, 1 and 2, both at the same costs, and where the strategy's total
return falls to the benchmark's between two of them, bisects six times
more to find the multiplier: "edge gone at ×1.4375 (still ahead at
×1.4219)", or "behind holding even at 0 cost", or "still ahead at ×2".
A rule whose edge is gone at ×1.2 depends on a cost estimate being right
to 20%. The console has it as a checkbox (about 20 backtests).

`--regimes` asks where the result came from: each step is labelled by the
market it started in, judged by the `--benchmark` symbol's (else the first
`--symbol`'s) trailing 200-day return from closes known then (above +10%
bull, below −10% bear, else sideways; under 200 days of cached history
unknown), and the strategy's returns in each regime are compounded and set
against holding that symbol over the same steps. sma_trend 50 on BTC
daily, 2020 to November 2026: bull +737% vs holding +381% (58% of the
time), bear +19% vs −32% (28%), sideways +123% vs +152% (14%): the trend
rule's edge was sitting out bear markets. The fill model is stated, not hidden; see
[doc/architecture.md](doc/architecture.md#backtest-fill-model). Two
approximations to keep in mind: instrument filters are today's, not
historical (on old, low prices today's coarser tick makes taker fills
slightly worse: SOL at about 1.84 in 2021 with a 0.01 tick costs up to
about 0.5% per fill), and a whitelist chosen today carries survivorship
bias.

### Hyperliquid perpetuals

`--venue hyperliquid` backtests Hyperliquid's perpetuals
(`hyperliquid:BTC`, `hyperliquid:kPEPE`: the coin's name, quoted in USDC)
without a key or wallet: everything comes from its public info endpoint.
`fetch-data` caches the candles, the funding history and the coin's
margin tiers. Hyperliquid keeps only the newest 5,000 bars of each coin
and interval (about 3.5 days of 1m, 7 months of 1h, 13 years of 1d), so
fetch early and keep the cache. Funding is paid every hour (8-hourly in
the oldest 2023 records). Read from the docs on 2026-12-25, not checked
against an account:

- Fee without `--fee`: the base tier, 0.015% maker and 0.045% taker, in
  USDC (an account's rate falls with volume and staking).
- Prices: at most 5 significant figures and 6 − `szDecimals` decimals;
  the bot takes the tick from today's price (BTC near $50,000: $1).
  Lot = 10^−`szDecimals`, minimum order value $10.
- Margin: each tier's maintenance rate is half the initial margin at its
  maximum leverage, so the Binance bracket arithmetic applies unchanged;
  the liquidation price is the same root as Binance's formula. No
  clearance fee: what is left of the margin stays with you.
- Hyperliquid liquidates on its mark price but publishes no mark history:
  backtests check the trade bar's range (a warning says so); paper runs
  sample the live mark (see below). Funding records carry no price, so the
  bar's open values each payment (in paper, the oracle price at the poll).

Not modelled: partial liquidation of positions above $100,000 (20% at a
time), the backstop liquidation, and a liquidation filled worse than its
price.

```sh
cargo run -p cli -- fetch-data --venue hyperliquid --symbol BTC --interval 1h --from 2026-06-01
cargo run -p cli -- backtest --venue hyperliquid --strategy sma_long_short --params p.toml \
    --symbol BTC --interval 1h --from 2026-06-15 --to 2026-12-01 --slippage-bps 2 \
    --leverage 2 --margin isolated
```

### Hedges: spot and perpetual together

`--perp-symbol` adds USDⓈ-M perpetuals to a Binance spot backtest
(`--venue binance`), each side in its own wallet as on Binance: spot
trades from `--initial-cash`, the perpetuals from `--perp-cash`, with
`--leverage`, `--margin` and `--perp-fee` (quote, default 0.0005). Nothing
moves money between the two wallets, as the bot can't live. Fetch both
caches first; `funding_carry` is the strategy built for it.

```sh
cargo run -p cli -- fetch-data --symbol BTCUSDT --interval 4h --from 2021-06-01
cargo run -p cli -- fetch-data --venue binance-usdm --symbol BTCUSDT --interval 4h --from 2021-06-01
cargo run -p cli -- backtest --venue binance --symbol BTCUSDT --perp-symbol BTCUSDT \
    --strategy funding_carry --params p.toml --interval 4h --from 2022-01-01 --to 2026-11-01 \
    --initial-cash 1000 --perp-cash 500 --leverage 2 --fee 0.001 --slippage-bps 2
```

### eToro

`--venue etoro` backtests eToro instruments (`etoro:AAPL`, `etoro:BTC`, any
symbol eToro lists) as the real asset: long only, no leverage, fees in
USD. eToro serves data only to a keyed account, so `ETORO_PUBLIC_KEY`
(your application's API key) and `ETORO_PRIVATE_KEY` (your account's user
key; a demo key works) must be set even for `fetch-data`. Stock markets
close over weekends and holidays, so a series is cut as delisted only
after 120 hours without a bar. eToro publishes no tick or unit step, and
its bars carry no quote volume (base volume is often missing too), so
`avwap` makes no decision there. When eToro's history endpoint fails
(it answered 503 for every symbol on 2026-12-27 and 28), `fetch-data`
takes daily and hourly bars from the recent-bars endpoint instead: the
newest 1000 (about four years daily), the same bars a live run sees,
with a note saying how far back they reach; run it again later for the
older ones. Other intervals keep the error. The API's observed quirks, dated, are in
[doc/venues/etoro.md](doc/venues/etoro.md).

Without `--fee`, each symbol pays what eToro says it charges:
`fetch-data` prices two what-if buys of $1,000 and $10,000 through eToro's
costs endpoint (nothing is placed). The same fee at both is a flat fee per
order, charged on every buy and sell; ten times as much is a rate. On
the demo account 2026-12-21: $1 on stocks (AAPL, PCAR), nothing on ETFs
(SPY: no fee line, and the bot's real SPY buy was charged 0), 0.99% on
BTC. The published eToro results charged SPY 0.02% a trade as if it paid
$1, which slightly overstates the cost of trading it. The endpoint prices
only buys, so a sell is assumed to cost the same. A demo key reads the demo
account's fees. `--fee` overrides this with one rate for every symbol.

`--cfd` backtests the symbols as eToro CFDs instead, so a strategy can
short them (`long_short_momentum`, `tsmom_long_short`, `sma_long_short`).
It is modelled on eToro's terms and a demo probe: 1x only, a fee rate each
way (0.15% unless `--fee` says otherwise), and a short is closed where its
loss reaches half its margin (filled like a stop: at that price, or at the
open after a gap). A 1x long is never closed out: eToro buys the real
share for it. Dividends are replayed (see above; a short pays them). Not
modelled, so stated: overnight fees (none on an easy-to-borrow short at 1x, but leveraged CFDs
pay them, which is why leverage above 1 is refused); and a long pays the
fee rate here where eToro charges the share $1 an order. `[etoro]
cfd = true` (with `[paper]`) paper trades the same model on live eToro
prices, filled locally, nothing sent; dividends reach it as eToro lists
them, read hourly (eToro adds one only after its ex-date, so it is booked
on the position held when it appears; `[etoro] dividend_tax`, default
0.3, is what a long has withheld) (`run --paper`; example
`config/examples/etoro/long_short_momentum-cfd.toml`). Add `cfd_fills =
"venue"` (no `[paper]`) and the orders go to the eToro account instead
(the demo account under `run --paper`, the real one only through the
three live locks): a sell from flat opens a 1x CFD short (`sellShort`,
market only, stop loss asked at twice the last close, which eToro caps at
1.5× the entry), a buy closes shorts oldest first, longs stay the real
share. No limit or stop order on the short side, and no order past flat
(close first, then open the other side), same as the paper model. Its
books are `data/<network>-etoro-cfd.db`, apart from real-only runs. Run
on the demo account 2026-12-17 (`sma_long_short`, 1m AAPL: two long round
trips, a short, a restart, its cover): books = account, `audit` clean.
Measured (model output):
`long_short_momentum` on AAPL, JPM, META, MSFT, UNH, V, XOM and QQQ, daily,
walk-forward 2022–2026: the picks chained +10.7% out of sample, the median
parameters −6.1% (the pick beat the median in 9 of 19 windows): a weak,
noisy result on eight names.

```sh
make etoro-stocks-data                                    # SPY, QQQ, AAPL, MSFT, AMZN daily
make etoro-stocks-backtest FROM=2024-01-01 TO=2026-11-01  # examples vs buy-and-hold SPY
# or any symbol and strategy:
make backtest VENUE=etoro STRATEGY=sma_trend SYMBOL=AAPL.RTH INTERVAL=1d \
     FROM=2024-01-01 TO=2026-11-01 SLIPPAGE_BPS=5 FEE=0.0002 HISTORY_LEN=100 \
     PARAMS=config/examples/etoro/params/sma_trend-aapl.toml
```

`config/examples/etoro/` has the params, two configs for your demo account,
and what to know: eToro charges $1 per stock order (charged as such when
`--fee` is left out), `.RTH` symbols trade regular hours and start in mid-2023,
plain symbols (`AAPL`, `SPY`) go back to 2018 daily.

## Data sources

A backtest has a venue and a source for its bars. The venue (`--venue`)
decides everything about trading: filters, fees, the fill model, the asset
class. The bars come from the venue too, unless `--source` names another
provider. Use one when the venue's own history is missing or unreliable
(eToro's history endpoint has answered with gaps and failures), or to check
a result on a second set of prices.

```sh
export TIINGO_API_KEY=...        # free account at tiingo.com
trade-bot fetch-data --venue etoro --source tiingo --symbol SPY.RTH,QQQ.RTH \
    --interval 1d --from 2019-01-01
trade-bot backtest --venue etoro --source tiingo --symbol SPY.RTH --interval 1d \
    --strategy sma_trend --params p.toml --from 2020-01-01 --to 2026-12-01 \
    --slippage-bps 1
```

`fetch-data --source` still reads the venue's filters and fee (so the
venue's keys are needed: eToro's for eToro symbols), and writes the bars
to the source's own cache, `data/klines/<source>/<TICKER>-<interval>.jsonl`.
They never go into the venue's cache: drop `--source` and the backtest runs
on the venue's bars again, untouched. `backtest`, `sweep` and the console
(*Bars from*) take the same flag; after a console backtest on a source the
chart draws that source's bars under its fills. Symbols map to the source's ticker by
dropping eToro's `.RTH` (`SPY.RTH` → `SPY`); Tiingo writes share classes
with a dash (`BRK.B` → `BRK-B`). Anything else: `--source-symbol
SPY.RTH=SPY,BRK.B=BRK-B` (a mapping for a symbol not in the run is refused,
so a typo can't fall back silently). Sources serve US stocks and ETFs, so
only eToro and Alpaca take one. Don't point an eToro crypto symbol at a
source: Tiingo's `BTC` is an ETF, not bitcoin.

| Source | Bars | History | Key | Licence |
|---|---|---|---|---|
| `tiingo` | daily only | 30+ years | `TIINGO_API_KEY` (free account) | free plan: your own personal use only; don't publish the cached bars |
| `alpaca` | 1m, 5m, 15m, 1h, 1d | from 2016 | `ALPACA_API_KEY_ID` / `ALPACA_API_SECRET_KEY` (free paper account) | Alpaca's market data terms; IEX feed |

Both are asked for raw prices, not adjusted ones. An adjusted series is
rewritten with every later split and dividend: the backtest replays splits
and dividends itself (`config/splits/`, `config/dividends/`), so adjusted
bars would count each dividend twice (once in the price, once paid) and
rescale a holding the split already rescaled. Tiingo's free plan allows 50
requests an hour and 1,000 a day (one request per symbol and range here).
Alpaca's free bars are IEX trades only, a small share of US volume: highs,
lows and volume can differ from the consolidated tape.

Days are re-cut to the venue's day so a strategy decides when a run would.
eToro's history bars run 17:00 to 17:00 New York, so a source's day D is
stamped 17:00 New York the day before to 17:00 on D (Monday's from
Sunday). The prices inside are the regular session's: the open is the 9:30
open, where eToro's `.RTH` day opens at the previous close and a plain
(24/5) symbol at the evening's price. On Alpaca days open at New York
midnight. Intraday bars keep their hours; for a `.RTH` symbol, bars outside
9:30–16:00 New York are dropped, and a plain eToro symbol's overnight
session has no bars from either source.

A backtest on a source prints a warning that its bars aren't the venue's.
Live and paper runs always read the venue's own feed (`run` has no
`--source`): orders fill at the venue's prices, so those are the prices a
run must decide on. Expect small differences between a sourced backtest and
the same strategy run live: opens, gaps, holidays, bad prints. Published
results on a source say so (`bars` in `site/results.json`). Neither source
has been read with a real key from this project yet (none at hand): Tiingo
answered the keyless and wrong-key requests as documented (403), and every
test plays both from canned replies.

## Console (web)

A local web page for watching your bots and market indicators, writing
script strategies, backtesting any strategy against buy-and-hold, and
writing a run config:

```sh
cargo run -p cli --features rhai -- console   # release binaries: trade-bot console
# open http://127.0.0.1:9186/
```

**My bots** puts every running bot on one page, whatever its venue. Turn
on `[api]` in each bot's config, giving each its own `listen` port, then add
the bots under *Edit list* with a name and that address. The console reads
each bot's read-only API every 15 seconds and shows:
- its strategy and network, and its last event;
- what it holds, with value, unrealized and realized P&L;
- totals per quote currency (USDT, USD and TWD aren't added together);
- per venue (`binance`, `binance-usdm`, `okx`, `etoro`, ...) the value the
  bots hold there and its share of everything held in that currency, in red
  above a threshold you set (default 50%, kept in your browser). It only
  warns; the limits that act are `[limits] max_exposure` and
  `account_max`. Bots that didn't answer are named and left out of the
  totals.

A bot that isn't running shows as unreachable. A tripped kill switch on
this machine is listed in red. A bot's books know its fills but not its
cash, so the view shows P&L, not account equity. A bot behind a token
(`TRADEBOT_API_TOKEN` on a server) needs the name of an env var holding
that token. The console reads the token from its own environment and
never writes it to disk.

**Services on this machine.** Under the bots, the console lists every bot
installed with `trade-bot service install` (see
[Running as a service](#running-as-a-service)), as systemd or launchd
reports it: running, stopped or failed, its pid and since when, its last
exit code (3 = the kill switch), whether its kill switch is set, and the
*My bots* entry it is (same name, the config's `name`, or its `[api]`
address). Each has Start, Stop and Restart:
- Stop goes through the service manager (`systemctl --user stop`,
  `launchctl bootout`), so the bot gets SIGTERM and closes out (open
  orders cancelled, positions stay); the console never kills a process.
  On macOS a stopped agent is unloaded until you start it here or log in
  again.
- Start is refused while the bot's kill switch is set. Review why it
  tripped, then run the bot once by hand with `--clear-kill-switch` (or
  delete the marker file the page names), and start it again.
- A service installed live (`--live --i-understand`) starts or restarts
  only after you type its name on the page.

Only services the bot installed can be named, one action at a time each.
Linux and macOS only.

**As an app.** `trade-bot console --app` opens the console in its own
window (Chrome, Edge, Brave or Chromium in app mode, else your default
browser) and stops 30 s after you close the last window; run it again
while it serves and it only opens another window. The page is also
installable: Chrome or Edge's *Install* button in the address bar, or
Safari's *File > Add to Dock* (macOS 14+), gives it a Dock or Start-menu
icon. An installed console is a window onto `trade-bot console`, so it
works only while that runs (`--app` starts it for you).

On macOS each release also has `TradeBot.app`
(`trade_bot_darwin_universal.<version>.app.zip`, Apple silicon and
Intel): unzip it, move it to Applications, open it, or let the installer
do it (`curl -fsSL https://sc0vu.github.io/trade-bot/install.sh | APP=1 sh`:
checksum-verified, into `~/Applications`, `APP_DIR` moves it). It runs `trade-bot console --app` with
`~/trade-bot` (or `TRADE_BOT_HOME`) as its working folder: `data/`
(run `trade-bot fetch-data` there, or point it at your cache) and
`strategies/` (the bundled scripts copied in on first start, never
overwritten); example params come from the bundle. Log:
`~/Library/Logs/trade-bot-console.log`. It is signed ad hoc, not by an
Apple developer ID, so the first open of a downloaded copy is refused:
*System Settings > Privacy & Security > Open Anyway*, or
`xattr -dr com.apple.quarantine /Applications/TradeBot.app` (the
installer's copy isn't quarantined).

- **Backtest indicators**: the form's *Indicators* field (e.g.
  `vix,nasdaq`) replays those series, as `--indicators` does (missing
  ones downloaded once), in
  the backtest and in *Check lookahead* (values known after each cut are
  rewritten too).
- **Market**: VIX, the S&P 500 against its 200-day average and the US
  high-yield spread ([Market indicators](#market-indicators)),
  each with its last year as a sparkline. Set a warning and an alert level
  per indicator and which side is bad: the tile turns amber or red past
  them (defaults VIX 20 / 30, S&P 0% / −5% below its average, spread
  4.5% / 6%; rules of thumb, not calibrated). Levels are kept in the
  browser. The page refreshes from Cboe and FRED when the cache is over
  12 hours old, and on *Refresh*.
- **Strategies**: pick a built-in (its params start from
  `config/examples/<name>.toml`) or a Rhai script in `strategies/`; edit the
  script and its params, *Check* builds it as a run would (a script's
  `check_params` included), *Save* writes `strategies/<name>.rhai`.
  *New script* starts from a small template.
- **Backtest**: any series `fetch-data` cached, with fee (blank = the
  venue's own, as `backtest` without `--fee`), slippage (required) and
  starting cash; results beside buy-and-hold of a symbol you
  pick on the same dates and costs, with both equity curves. It runs the
  same code as `trade-bot backtest`, so the numbers match it exactly.
- **Chart**: candlesticks and volume of any cached series (zoom, pan,
  crosshair; pick venue, symbol, interval and dates, blank = the newest
  5000 bars), drawn with TradingView Lightweight Charts served by the
  console itself (no CDN, works offline). After a backtest it switches to
  the run's range and shows every fill as a marker (buy below the bar, sell
  above; *STOP* for a stop order, *EXIT* for the engine's own close at a
  delisting, kill switch or guard, *LIQ* for a venue liquidation or CFD
  close-out), the lines the strategy decides by (SMA and band for
  sma_trend / sma_long_short, both averages for dual_ma_cross, mean and
  lower band for bollinger_reversion, the channel for donchian_breakout,
  entry and stop levels for atr_breakout, supertrend, ichimoku, the
  anchored VWAP and its band for avwap: computed by the strategy's own
  code, each bar from bars up to it), oscillators in their own pane right
  under the price (RSI with its oversold / overbought levels for
  rsi_reversion, MACD, signal and histogram for macd_cross, %K and %D with
  their levels for stochastic), and in panes below, time-synced, its
  equity, the buy-and-hold benchmark and the drawdown. Hover or click a bar for its prices, line values and fills
  (quantity, price, fee, realized P&L of a closing fill, order kind). A
  multi-symbol run: pick the symbol; equity is the whole account. Read
  only: nothing on the chart places or changes an order.
  *Open full chart* (`/chart`) gives the same chart the whole window, laid
  out like a trading terminal: a toolbar with a symbol search over the
  cache, interval buttons (those cached), candles / bars / line,
  the strategy's lines as toggles, fit and reset; a legend at the top left
  that follows the crosshair (OHLC, volume, line values); volume at the
  bottom of the price pane; equity and drawdown in panes you can resize by
  dragging; and a side panel with the backtest form, the report (strategy
  vs buy-and-hold) and the fill list: click a fill and the chart scrolls to
  it. Dark by default; the sun/moon button switches, remembered by the
  browser. Opened after a backtest on the console page, it reruns that
  backtest there.
- **Check lookahead**: reruns the strategy with every candle after a cut
  point rewritten, at 10 cut points, and fails if any decision or fill up
  to the cut changed (the strategy read ahead). It says so when a pass is
  vacuous (the strategy never traded differently).
- **Check restart**: stops the run at up to 10 points where nothing is
  working, restarts it from its saved state, and fails if the fills
  change (its `save_state` / `restore` loses something). It says so when
  no restart happened while holding a position.
- **Run config**: the questions of `trade-bot config init`, one at a time
  (same code: answers replayed on the server each step), with *Back* and
  *Start over*. The result comes with its check, to *Download* or *Copy*,
  and *Use in backtest* fills the backtest form with its strategy, params
  and market (saying which series still need `fetch-data`). Nothing is
  written on the server; keys are never asked for, the check only names
  the ones the server's env file will need.
- **Safety**: loopback only (an SSH tunnel to reach it from elsewhere),
  reads no keys, places no orders. It refuses requests from other web pages
  (wrong `Host` or `Origin`, or a write that isn't JSON), and writes only
  `strategies/*.rhai` (and the indicator cache, `data/macro/`). One
  backtest runs at a time.

Not yet: starting and watching paper runs from the page.

## Filings and depegs

Two keyless warnings the engine acts on, whatever the strategy does, in
backtests and runs alike:

- **SEC 8-K filings** of whitelisted US stocks (eToro, Alpaca), from SEC
  EDGAR. Set env `SEC_USER_AGENT` to a name and contact email (SEC asks
  every automated client for one; the bot stays under 5 requests a second,
  half SEC's limit; the value is never stored or logged). A filing counts
  as known 15 minutes after EDGAR accepted it: a run polls every 5 minutes
  (at most 10), so a backtest never acts sooner than a run could. For
  `window_days` (365) after an 8-K with item 1.03 (bankruptcy or
  receivership) orders that open or add on the stock are refused; item 3.01
  (delisting notice, failure to meet a listing rule) too only with
  `listing_notice = true` (backtest `--listing-gate`): off by default
  because 3.01 also covers a voluntary move between exchanges (Walmart
  filed one for its 2025 move to Nasdaq), which would cost a year of
  entries on a healthy stock. `exit_on_bankruptcy = true` also closes the
  position. Strategies read them as `ctx.filings(id)`.
- **Stablecoin depegs**: Bitstamp's hourly USDT/USD and USDC/USD closes
  (keyless). Depegged once 2 consecutive closes are more than 2% from $1,
  pegged again after 2 within it; a bar counts as known 10 minutes after its
  close. While depegged, orders that open or add on instruments quoted in
  the coin are refused: their price moves with the quote, so a trend rule
  would buy the quote's fall. On 2021–2026 history this trips only for USDC
  in March 2023 (from 07:00 UTC on the 11th, 20 hours, and again 16 hours
  on the 12th); USDT's 0.97 print in May 2022 lasted one hour. `[depeg]
  exit = true` also closes those positions, but a spot sell is paid in the
  depegged coin: it ends price exposure, not exposure to the coin.
  A run trades one quote, so a strategy can't leave it on its own. What it
  holds in the coin is shown: the snapshot's `quote_exposure` (`/status`,
  a dashboard panel while depegged, `tradebot_quote_depegged`, and the
  cash as `tradebot_quote_exposure` with `include_money`) and one backtest
  line per depeg with the cash held at its start and end. The way out is a
  pair of another stablecoin quoted in the run's quote: whitelist it
  (`USDCUSDT` in a USDT run) and set `[depeg] exit_to = "USDCUSDT"` (with
  `exit = true`; backtest `--depeg-exit-to`): once the quote depegs and
  everything else is sold, the engine buys it with all the quote the
  broker can spend, once per depeg. An ordinary buy of a whitelisted
  coin, so the one-quote rule holds; not bought while that coin is off its
  peg too (watch both: `assets = ["USDT", "USDC"]`), and held after the
  peg returns. Local paper runs and backtests only: a venue broker's books
  hold the bot's fills, not the account's quote cash, so on a venue
  convert the quote by hand (to fiat or another stablecoin). A strategy
  that trades its whole universe sees the pair too.

```
SEC_USER_AGENT="Jane Doe jane@example.com" trade-bot backtest --venue etoro \
  --strategy sma_trend --symbol AAPL --interval 1d --from 2022-01-01 \
  --slippage-bps 5 --filings AAPL
trade-bot backtest --strategy dca --symbol BTCUSDC --interval 1h \
  --from 2023-03-09 --to 2023-03-15 --slippage-bps 5 --depeg USDC
```

A filings cache missing or written before `--to` is downloaded first (with
the agent set; else the cache alone, with a warning); a depeg cache ending
before `--to` is extended. Runs keep both caches current. The ticker map is
today's: a company no longer listed can't be looked up by ticker. The
console's backtest form has the same fields (*SEC filings of*, *Depeg
guard on*), and script strategies can read both (`ctx.filings`,
`ctx.filed`, `ctx.depegged`, `ctx.quote_depegged`: doc/scripting.md).

## Market indicators

Market-wide readings, from public sources with no key and no venue
account (a Binance-only setup gets them the same way):

| Indicator | Source | Shown as | History served |
|---|---|---|---|
| VIX | Cboe `VIX_History.csv` | daily close, points | from 1990 |
| S&P 500 vs its 200-day average | FRED `SP500` | (close / mean of last 200 closes − 1) · 100 | last 10 years (FRED's license) |
| US high-yield spread | FRED `BAMLH0A0HYM2` (ICE BofA OAS) | percent | last 3 years (ICE's license) |
| Nasdaq Composite vs its 200-day average | FRED `NASDAQCOM` | as the S&P 500 | from 1971 |
| Baa corporate spread over the 10-year Treasury | FRED `BAA10Y` | percent | from 1986 |
| St. Louis Fed Financial Stress Index | FRED `STLFSI4` (weekly) | index, 0 = normal | from 1993 |

```sh
cargo run -p cli -- fetch-macro      # cache under data/macro/, print the latest values
```

The [console](#console-web) shows them with thresholds you set and fetches
them itself when its cache is stale. Each tile's ⓘ (and each row's on the
run dashboard) explains the series and its usual reading, e.g. VIX over
30 = fear. Rules of thumb for context, not trading signals.

The cache keeps every row it has seen, so history grows past the sources'
windows from the first fetch on; a revised value replaces the old one.

**Why the last three are there.** FRED may serve the S&P 500 for only 10
years and ICE's high-yield spread for only 3 (their data licenses). Three
years hold no crisis, so a filter on the spread can't be tested on them,
and ten years leave out 2008. The three FRED series without that limit
stand in for backtests:

- **Nasdaq Composite** for the S&P 500: more tech, but on the same side of
  its 200-day average most of the time; they part most in 2000–2002.
- **Baa spread** (Moody's) for high yield: an investment-grade spread, so
  smaller (about 1.5–2.5% in calm years against 3–5%), but it widens in
  the same stresses (2008, 2020).
- **Financial Stress Index**: one weekly reading built from 18 rates and
  spreads, credit spreads among them; 0 is normal stress.

They are substitutes, not the same series: a backtest on them answers
"does a regime filter like this help", not "does this exact one". Your own
data can go in too: the cache is plain `date,value` CSV at
`data/macro/<key>.csv`, and a fetch keeps rows already there (a licensed
S&P or ICE file, for example). Stooq's long S&P history is not used: its
downloads now sit behind a JavaScript browser check, which, like CNN's,
is a bot block this tool doesn't work around.
Backtests replay them for strategies that read `ctx.indicator` (Rhai:
`ctx.indicator("vix")`):

```sh
cargo run -p cli --features rhai -- backtest --strategy rhai --params regime.toml \
  --symbol BTCUSDT --interval 4h --from 2018-01-01 --to 2026-12-01 \
  --slippage-bps 5 --indicators vix,nasdaq,baa10y
```

Each series goes to the strategy as its raw value (an index level, a
percent), not as the console's "vs average": the strategy computes what
it needs.

A run receives them too: list them in the config and the bot downloads
them every `poll_minutes` (default 60) into the same cache, handing each
value to the strategy at the same moment a backtest would (day D at the
first market event from D + 2 days, 00:00 UTC, the weekly stress index
D + 7; one that turns up later
arrives with the next event). The cached history goes out before the
first decision, so a restart sees what a backtest would. A failed download
is a warning; the strategy should check the age of what it has.

```toml
[indicators]
series = ["vix", "sp500"]
```

To verify locally, `config/examples/macro/` holds a gated strategy, the
same rule without the gate, and buy-and-hold, with their measured results:

```sh
make macro-data       # fetch-macro + BTC 4h klines since 2017-09-07
make macro-backtest   # the three, 2018-01-01 to 2026-12-01 (MACRO_FROM, MACRO_TO)
```

Measured 2026-12-07 (BTC 4h, 1000 per entry of 3000 cash, fee 0.1%, 5 bps):
the VIX + S&P gate returned +27.2% (drawdown 20.1%) against +49.1% (24.7%)
for the same trend rule ungated and +114.3% (55.3%) for holding. It cost
22 points of return for 4.5 points of drawdown: no edge on these params.
Tuned walk-forward (thresholds and windows picked on each past year,
scored on the next 90 days) it chained +83.0% against +109.9% for the
ungated rule: no edge there either.

**When a value counts as known in a backtest.** Neither Cboe nor FRED
records when each historical value was published, so a backtest has to
assume a delay. The value of day D is taken as known at **D + 2 days,
00:00 UTC**, and only from then does a strategy see it. Why 2 days:
Cboe posts a day's VIX that evening and FRED posts the next morning, US
time. "D + 1, 00:00 UTC" would hand a strategy values before they were
out. The two ways to be wrong are not equal: stamping too early lets the
backtest trade on news no live run had yet, which makes it look better
than it can be; stamping too late only delays a reaction by up to a day,
which costs a little. So the rule errs late. The weekly St. Louis Fed
stress index (`stlfsi`) is the exception: FRED dates each value by the
Friday ending its week and posts it the next Wednesday (Thursday in a
holiday week), so it counts as known at **D + 7 days**. A backtest prints
the delay as a note for every series it replays.

Two series didn't exist for most of their history. `STLFSI4` was first
published on 2022-11-10 and the broad dollar index (`usd_broad`) on
2019-02-04 (FRED's archive of past releases, ALFRED, starts there); their
earlier values were computed afterwards with today's method, which
nobody could have used at the time. A value dated before the launch
therefore counts as known only from the day after it, so a backtest that
starts earlier sees none and warns. Four series are also revised after
publication (`stlfsi` re-estimates its whole history every week;
`usd_broad` reweights yearly; `net_liquidity` and `stablecoins` restate now
and then). The cache keeps only today's values, so a backtest using them
reads revisions made after each decision and warns that it does.

To replay the FRED ones as first published, get a free API key at
fred.stlouisfed.org (My Account, API Keys) and put it in `FRED_API_KEY`.
`fetch-macro` then also stores each day's first release of `stlfsi`,
`usd_broad` and `net_liquidity` under `data/macro/first/`, and backtests
replay those instead (a backtest asking for one downloads it once; a
`fetch-macro` within a day of the last download keeps them, since first
releases never change once out). Days
before FRED's archive starts come as its earliest copy (stress index
2022, dollar index 2019, net liquidity parts 2008–2016). The key is read
from the environment only and never printed. With the key, today's FRED
values come through the API as well (FRED's chart download host refused
every series on 2026-12-20 while the API answered). Measured that day:
first releases differ from today's values by a median 13.9% for `stlfsi`
(2.2% since 2023) and 1.4% for `usd_broad`; `net_liquidity` barely moves
(at most $5 bn). `stablecoins` stays as
revised: DefiLlama keeps no record of first releases. Live runs are
unchanged: a run sees each value when it comes out, which is the first
release.

**Rates.** Nine more FRED series, all with full histories:

| key | FRED | from |
|---|---|---|
| `fed_funds` (effective fed funds) | DFF | 1954 |
| `tbill_3m` (3-month T-bill) | DTB3 | 1954 |
| `ust_2y` (2-year Treasury) | DGS2 | 1976 |
| `ust_10y` (10-year Treasury) | DGS10 | 1962 |
| `curve_10y2y` (10-year minus 2-year) | T10Y2Y | 1976 |
| `curve_10y3m` (10-year minus 3-month) | T10Y3M | 1982 |
| `real_10y` (10-year TIPS) | DFII10 | 2003 |
| `breakeven_10y` (10-year breakeven inflation) | T10YIE | 2003 |
| `usd_broad` (broad dollar index) | DTWEXBGS | 2006 |

The Fed posts the rates the business day after the day they describe, so
Friday's value appears on Monday. Each value therefore counts as known 2
days after the next weekday, 00:00 UTC. That is a day late in a normal
week and still after the posting when that weekday is a holiday. The
dollar index comes out weekly on Mondays, so a value counts as known 2
days after the Monday that follows its week. The rates are market prices
and are never revised (the dollar index is: see above). Monthly figures (CPI, payrolls) are left
out: they are revised after first release, and using them without each
release's first-printed numbers would leak later knowledge into the past.
As trading signals, the rates offer few episodes to test on: about one
curve inversion and one hiking cycle since 2018.

**Stress, crypto sentiment and liquidity.** Four more series:

| key | what | source | from | known |
|---|---|---|---|---|
| `vix3m` | 3-month VIX (the page shows VIX / VIX3M: above 1 = inverted, near-term stress) | Cboe | 2009 | D + 2 |
| `crypto_fng` | Crypto Fear & Greed, 0–100 | alternative.me | 2018 | D + 1 |
| `stablecoins` | USD stablecoins outstanding, $ billion | DefiLlama | 2017 | D + 2 |
| `net_liquidity` | Fed balance sheet − Treasury account − reverse repo, $ billion, weekly | FRED WALCL, WTREGEN, RRPONTSYD | 2003 | D + 3 |

Strategies get raw values: for the term structure a script divides `vix`
by `vix3m` itself. Fear & Greed is published just after 00:00 UTC on the
day it is stamped with, so D + 1 is the earliest safe time. Net liquidity
uses Wednesday levels from the Fed's Thursday-afternoon release (Friday
in a holiday week), so it counts as known on Saturday. DefiLlama
sometimes corrects past stablecoin values. A backtest uses the history as
it reads today, so it can differ slightly from what a live run would have
seen then. These are context and regime filters. Few stress episodes
fall inside their histories, so any edge they appear to give rests on a
handful of events.
Measured: holding BTC or QQQ only while net liquidity grows (above its
13-week mean or its level N weeks back) halved the time in the market and
the drawdown but, chosen walk-forward, trailed holding on both and the
ungated trend on both (results `net-liquidity-gate`,
`research/net_liquidity.rhai`).

CNN's Fear & Greed index is not included: its endpoint refuses
non-browser clients.

## Research notes

`trade-bot research` writes a dated note on one stock: the figures come
from this program, the prose from Claude, and a checker ties each figure
in the prose to its source.

```sh
trade-bot fetch-data --venue etoro --symbol NVDA --symbol SPY --interval 1d --from 2019-01-01
trade-bot research --symbol NVDA --facts-only   # the fact table only: free, no API call
trade-bot research --symbol NVDA                # writes data/research/NVDA-<date>.md
```

1. **Facts, computed here.** From the cached daily bars, put on today's
   scale with `config/splits/`: the last close, 1/3/5-year returns, the
   52-week range, the largest fall from a peak and annualized volatility.
   Bars that jump more than 30% and come back the next day are left out
   as data errors, and the note lists them. Also the benchmark's
   returns over the same windows (`--benchmark`, default SPY), trailing
   dividends and yield, and the newest cached VIX, 3-month bill and
   10-year yield. With `SEC_USER_AGENT` set, the note adds three years
   of revenue, net income, operating cash flow and diluted EPS from SEC
   EDGAR 10-K filings, plus revenue growth and net margin, and the last
   four quarters of revenue and net income with each quarter's revenue
   growth over the same quarter a year earlier. Quarters are only the
   ones SEC's calendar frames publish (`CY2024Q3`): a fiscal fourth
   quarter shows up only where a filing reports those three months, and
   it is never worked out as the year minus three quarters. Set it to a
   name and contact email, as SEC asks of automated clients. It is cached
   for a day under `data/research/sec/`.
   Two backtests run on the cached bars through the `backtest` command's
   own code: `buy_and_hold` and `sma_trend` (SMA 50, band 0), over the
   last 5 years (or the whole cache if shorter), with 10,000 USD of cash,
   9,000 USD per entry (sma_trend with `reinvest`: plus its realized
   P&L, so a loss shrinks the next entry instead of pricing it out), the
   venue's cached fee, 5 bps slippage, and dividends replayed. Each gives
   four facts, labelled model output: total return, the largest fall of
   equity from a peak, Sharpe, and time in market. A fifth fact counts
   refused orders, if any. When bars were left out as data errors, the window starts
   60 bars after the last of them, because the backtest would trade such a
   bar as real. `--no-backtests` skips both.
2. **Prose, by Claude** (`--model`, default `claude-opus-5-6`). The model
   gets only the fact table and must cite a fact id after every figure,
   like `[F3]`. It gives no price targets and no trade advice, and it
   labels its interpretation as opinion.
3. **A checker.** Every number in a sentence must appear in a fact that
   sentence cites. A Markdown table row counts as one sentence. Currency
   signs, units and words around a number don't matter (`$243.31`,
   `243.31 USD`, `25.0 percent`); neither do thousands separators,
   parentheses or ranges (`2023–2026` is two numbers). A number written
   without a sign matches the fact either way ("fell 25.0%" for
   `-25.0%`). A number written with a minus (`-` or `−`) needs a negative
   fact, and one with a plus needs a fact that isn't negative. So a sign
   flipped in writing fails, but one flipped in words ("rose 25.0%" for
   `-25.0%`) gets through. A draft that fails is sent back once with the
   list of problems. If the second draft fails too, it is saved as
   `<note>.rejected.md` and the command exits 1.

After the call, one line on stderr gives the tokens used and, for Opus
5.6 / 5.5 and Sonnet 5.6 / 5.5, an estimate in USD at list price
(thinking is counted in the output tokens). Other models get the token
count only.

The fact table and the data notes close the note, so a reader can check
every figure. The checker proves each number was copied from a cited fact.
It can't prove the sentence around the number reads it right: the table
is there for that.

Credentials: `ant auth login`, or set `ANTHROPIC_API_KEY`. The ant CLI is
at <https://platform.claude.com/docs/en/cli-sdks-libraries/cli/quickstart>.
Each note is one or two API requests. Opus 5.6 needs the organization's
30-day data retention; under zero data retention pass `--model
claude-opus-5-5`. The cost per note has not been measured. Tests use
canned replies and never call the API.

## Paper and live trading

Paper trading uses fake balances on one of two Binance environments. Keys
belong to one environment; a key used on another is refused with `-2015`.

| `exchange.network` | Keys from | Notes |
|---|---|---|
| `testnet` | testnet.binance.vision | The default |
| `demo` | demo.binance.com (Demo Trading) | Prices track mainnet |
| `live` | binance.com | Real money; needs all three locks |

```sh
export BINANCE_API_KEY=… BINANCE_API_SECRET=…   # better: from a gitignored .env
make run-paper
```

A live run can keep a share of its quote cash in Binance Simple Earn
(`[earn] enabled = true`, `ratio = "0.1"` for 10%): every hour, while no buy
is working, it tops the Earn balance up or redeems it back to that share,
and strategies trade from the rest. Flexible products by default; a locked
product is only topped up, never redeemed early. Binance serves Simple
Earn on its live host only, so the config refuses it on testnet and demo.

When a coin the bot trades is scheduled for delisting, the bot stops
buying it at once and sells what it holds `delist_exit_hours` (default 24)
before the delisting, whatever the strategy does. A live run reads the
schedule from Binance every hour; Binance publishes it on its live host
only, so testnet and demo runs never see one. Every run also checks each
pair's trading status every minute: while Binance has a pair halted, the
bot sends no orders on it and multi-coin strategies carry on without it.

What a run does:

1. Checks the key with a read-only signed request before trading.
2. **Reconciles** with Binance. It records fills that happened while the bot
   was down, cancels orders it left open, and refuses to start if an order
   it placed under another database is still open. If that database is
   gone for good, `run --paper --cancel-orphans` cancels those orders and
   starts; anything they already filled stays in your account but outside
   the bot's books. Don't use it while another copy of the bot is running:
   it cancels that copy's orders. Orders other people placed are left alone
   and only logged.
3. Trades on closed candles. Orders, fills, cancels and rejections are
   logged by id; money values stay out of info-level logs.
4. On Ctrl-C, SIGTERM or SIGHUP, stops and cancels its open orders. A
   second signal skips that cleanup, and the next start finishes it.

Orders and fills are kept in a per-network SQLite database (default
`data/<network>.db`). It is stamped with its network, so a demo database
can't be opened for a live run. Positions survive restarts.

For your own UI or scripts, enable `[api]`: `GET /status`, `/positions`,
`/open-orders`, `/orders?limit=N` and `/trades?limit=N` return JSON (money as
decimal strings). A trade's `client_order_id` matches its order in
`/orders`; its `order_id` is per run (`o-1`, `o-2`, … every run). It is read-only by design: nothing over HTTP can place or
cancel an order or switch networks.

To watch it, enable `[metrics]` (and `[log] file` for logs) and start the
Prometheus, Alertmanager, Loki and Grafana stack in
[`deploy/`](deploy/README.md): a dashboard with the bot's logs, plus alerts
for a stalled feed, a stuck strategy, Binance errors and the bot being
down. Execution is measured too: each market or stop fill's slippage
against the price it was decided on (`tradebot_fill_slippage_bps`, beside
the run's assumed `slippage_bps`), how long the venue takes to accept an
order, and every difference a reconcile or account check finds between
the books and the venue; alerts fire when fills cost over 3x the assumed
slippage, acks are slow, or the books and the venue disagree. Datadog, Grafana Cloud and other backends read the same `/metrics`
and JSON log lines.

For a long-running bot, run it under a supervisor (for example systemd with
`Restart=always`). A crash or `kill -9` can't be handled in-process, and
until the bot restarts and reconciles, its orders on Binance go unwatched.

**Dead-man's switch (`[exchange] cancel_after_secs`).** On OKX and Binance
USDⓈ-M the venue itself can cancel the bot's orders when the bot stops
checking in: the bot renews a venue timer every third of
`cancel_after_secs` while its engine is making progress, so a killed
process, a power cut, a dead network or a stuck engine leaves orders
working for at most that long, not until the next start. A cancel by the
venue reaches the books and the strategy like any other cancellation (the
order leaves `open_orders`; fills it had are kept). A clean exit cancels
the orders itself and then turns the timer off.

| Venue | Default | What the venue cancels |
|---|---|---|
| OKX (`cancel-all-after`, tag level) | 60 s | this run's regular orders only (tagged with its run tag); stops and other bots' or manual orders are never touched |
| Binance USDⓈ-M (`countdownCancelAll`) | off | every open order on the run's symbols, **stops included** (checked on demo 2026-12-27) |

The bot keeps venue-side stops by default, so on Binance USDⓈ-M the switch
is on only when `cancel_after_secs` is set. The timeout is 10 to 120
seconds and at least three request timeouts (`3 × http_timeout_secs`);
`cancel_after_secs = 0` turns it off. Other venues and local paper runs
refuse the setting: Binance spot and eToro have no such timer.

Live trading:

```sh
# config: mode = "live", [exchange] network = "live"
cargo run -p cli -- run --live --i-understand
```


**Watching a run.** With `[api] enabled = true` and `dashboard = true`, a
running bot serves a dashboard at <http://127.0.0.1:9185/>: the run, its
positions with value and P&L, open orders, the latest
bars, a candlestick chart of the run's bars (as many as the strategy keeps,
new ones added as they close) with its fills as markers and its working
orders and average entry as price lines, and the strategy's own lines
(oscillators in small panes below; the full-window chart is at `/chart`),
the market indicators the strategy has (with `[indicators]`), and
recent trades and orders, updated the moment the bot handles
an event (it follows `/events`, a server-sent event stream). On eToro the
bot also polls the live bid and ask every 10 s, so positions are valued at
the price they would close at between bars; elsewhere at the last close.
`http://<listen>/chart` is the same run in a full window, laid out like a
trading terminal (dark by default, a sun/moon button for light): pick an
instrument of the run, candles / bars / line, volume, a legend that
follows the crosshair, fills as markers, working orders and the average
entry as dashed lines, and the lines the strategy decides by (an SMA, a
channel, bands; RSI, MACD or stochastic in a pane of their own with their
levels), toggled from *Indicators*. The lines come from the strategy's own
code over the bars the API keeps, each bar from bars up to it; a second
copy of the strategy is built from the config for this, so the running one
is never touched. A side panel shows P&L, positions, working orders and
the recent fills: click a fill and the chart scrolls to it. Same token
flow, same read-only rule.
How the page works: [doc/architecture.md](doc/architecture.md#dashboard-how-the-page-stays-current). It is
read-only like the API behind it (nothing on it can place or cancel an
order), loopback by default, and asks for the token when one is set.
It installs as an app (*Install* in Chrome or Edge,
*Add to Dock* in Safari); browsers install only from loopback or HTTPS,
so reach a remote dashboard through an SSH tunnel to install it.
### eToro

`exchange.venue = "etoro"` trades through eToro's API: `run --paper` on
your **demo** account (`exchange.network = "demo"`), real money only with
the same three locks as Binance. eToro is a broker, not an exchange: a
buy opens a position (by amount or units), a sell closes positions, and
every order is accepted first and executed later, so the bot polls each
to its outcome; a late refusal (eToro's ~$10 minimum, a closed market)
drops the order unfilled. eToro charges its fee on top of a buy's amount:
about 1% each way on crypto, and $1 per stock order (seen on the demo
account: $2 round trip on a $20 trade). Bars are polled a few seconds
after each interval boundary; a closed market simply produces none. Give
the bot its symbols to itself: a sell closes the account's oldest
positions on that symbol, so the bot refuses to start, and stops while
running, when the account's units on a symbol differ from its books
(positions opened by hand, or a stock split missing from the split list). A
position of the bot's that you closed yourself (in the eToro app, or a
stop loss) is the exception: the next start finds its close in eToro's
trade history (the last year) and books the sale, fee unknown (0), with a
warning. A close made while the bot runs stops it; restart to book it. Dividends
eToro pays or charges on the account are not booked in the bot's books
(it compares units with the account, not cash), so the books' realized
P&L leaves them out. eToro's own rules for a partial close apply: it
must take at least eToro's minimum (about $10; smaller is refused before
sending) and leave at least $1 (a sell that would leave less closes the
whole position). eToro publishes no unit step; the bot uses the 6 decimals
every position eToro opened carried. eToro limits requests per key (about 60–120 a minute by kind); the bot
spreads them out (at most one a second per kind), resolves all symbols in a
few batched requests at start, and waits out and retries a "too many
requests" answer. Two bots on the same key share eToro's limit, so keep
them few.

Orders eToro can take, and how the bot maps them:

| Strategy order | On eToro | Note |
|---|---|---|
| Market buy / sell | Open a position / close positions | |
| Limit buy below the market | Market-if-touched (`mit`) at the limit | Executes at market once touched: can fill worse than the limit |
| Limit buy at or above the market | Market buy | eToro's `mit` above the market would wait for a rise, like a stop |
| Resting limit sell above the market | Take-profit on positions whose units add up exactly to the order | Partial quantities can't rest |
| Limit sell at or below the market | Market close | |
| Immediate-or-cancel limit, stops | Refused | eToro's `limitIOC` ignored its limit on the demo account |

Backtests with `--venue etoro` fill limits the same way (on a touch, with
slippage, never capped at the limit) and refuse the same orders.

Fees and take-profit closes come from eToro's private WebSocket feed: it
is the only place eToro reports a close's fee. If the feed is down, the
bot still settles fills from REST and logs the close fee as unknown. A
request whose connection fails before eToro answers is retried twice
with the same request id, which eToro deduplicates.

Stocks keep market hours. The bot asks eToro every minute whether each
instrument can be traded now. A closed market isn't treated as a halt:
eToro accepts orders while closed and fills them when the market opens
(the order shows as "waiting for market"), which is where a backtest
fills them too. So a daily strategy deciding after the close still
trades, at the next open; and a strategy over several instruments
(`etoro:AAPL` with `etoro:BTC`, say) stops waiting for a closed stock's
bars and keeps trading the ones that are open.

US stock hours: `etoro:AAPL` (the plain symbol) trades eToro's 24/5
session, about 23.5 hours a day from Sunday 20:05 to Friday 16:00 New York
time, so US stocks trade through Asian and European daytime;
`etoro:AAPL.RTH` trades regular hours only (9:30–16:00). They are two
eToro instruments: both may be whitelisted, each with its own position.
Bare `AAPL` / `AAPL.RTH` work too on `exchange.venue = "etoro"`. The 24/5 session
pauses twice a day (19:50–20:05 and 03:50–04:05 New York): eToro reports
the stock closed, and orders wait as above. Checked on the demo account
2026-12-07 at 01:54 New York: a market buy of `AAPL` filled at once as
the real share. Overnight costs more: the spread was 0.67 on 345
(~19 bps) against ~1 bp at the regular close, and hourly volume was
hundreds of shares instead of millions. eToro's what-if cost endpoint
priced the spread on a $1,000 buy at $1.21 (12 bps) at 03:55 New York,
matching the quoted bid/ask (within cents on later checks): the quote is
what a fill pays. History is
bid-side, so a buy pays the whole spread and a sell none; slippage is
charged on both, so set it near half the spread. Backtests and paper runs
take a rate per US session (New York time, daylight saving followed,
holidays not): `--slippage-bps` in regular hours, `--slippage-extended-bps`
pre/after-market (4:00–9:30, 16:00–20:00), `--slippage-overnight-bps` at
night and on weekends (`[paper] slippage_extended_bps` /
`slippage_overnight_bps` in a run config; `make backtest
SLIPPAGE_OVERNIGHT_BPS=12`).

Measured on the demo account's quotes, read every 15 minutes, 2026-12-07
to 12-18, when the logger's last session closed. A quote counts only if eToro had priced it within the last 5
minutes. The figures are half the median spread, in bps, so they compare
directly with a slippage rate:

| | regular | extended | overnight |
|---|---|---|---|
| SPY, QQQ | 0.2 | 0.6 | 0.6 |
| NVDA | 0.8 | 2.3 | 2.8 |
| AAPL | 0.6 | 2.9 | 9.1 |
| MSFT | 1.0 | 5.1 | 11.4 |
| readings per symbol | 463 | 173 | 122 |

The p90 spread is about 1.5× the median in regular hours (MSFT 2×) and
1.2–1.5× overnight. The `.RTH` symbols quote the same spreads as the plain ones
during regular hours. So 5 bps in regular hours is conservative for
these large names; it is what the examples use. About 6 extended and 12
overnight covers the single stocks (overnight p90: AAPL 11.7, MSFT
13.7). The overnight readings come from five nights (December 8 and 15
to 18), so treat them as a level, not a precise rate.
Daily bars run 17:00 to 17:00 New York (21:00 UTC in summer, 22:00 in
winter). Both eToro endpoints serve the same daily bars but stamp them
differently: the history endpoint (what `fetch-data` caches) at the 17:00
open, the recent-bars endpoint a live run polls at 00:00 UTC of the day
the bar ends. Checked 2026-12-28 on SPY, AAPL, AAPL.RTH and BTC: 1000
daily bars each (back to 2022, both clock changes every year), all four
prices equal once restamped. The live feed restamps each daily bar to the
history's open time and polls hourly, so it takes a bar a few seconds
after 17:00 New York, and a backtest and a daily live run see the same
bars at the same times. Hourly bars match as served (UTC hours); 4h bars
were not compared (the history endpoint answered 503). Volume
figures are unreliable. eToro also lists
`AAPL.24-7` with weekend prices; the bot hasn't been checked against it.

eToro's close-position endpoint refused every request on 2026-12-07
("ExternalOperationData should be not null", a field its docs don't
list) and worked again from 12-08. A whole close and a partial close were
both checked on demo on 12-14. Only USD-priced instruments are
supported (a London or Tokyo stock is refused). On a real account US
stocks need a W-8BEN on file with eToro; declare it with `[etoro]
w8ben_signed = true`, or the bot refuses them at start.

Every eToro API behaviour the bot works around (rate limits, bar stamps,
the history endpoint's outages, order quirks), each with what the bot
does and the date it was seen: [doc/venues/etoro.md](doc/venues/etoro.md).

### MAX (MaiCoin)

MAX has no testnet, so the bot never sends it orders yet. With
`exchange.venue = "max"`, `run --paper` trades MAX's live closed bars
against the local paper broker: the same fill model as `backtest` (next
bar's open, stated fee and slippage), no API key, nothing sent to MAX.
Positions are in memory: each run starts flat from `paper.initial_cash`,
unless `[paper] persist = true` (see "Paper books on disk").

```toml
whitelist = ["BTCTWD"]
[exchange]
venue = "max"
interval = "1m"
[paper]
initial_cash = "30000"   # TWD, the first instrument's quote
fee = "0.0016"           # MAX VIP 0 taker; yours if lower
slippage_bps = "20"
```

`mode = "live"` or `--live` with MAX is refused.

### Binance.US

Binance.US has no testnet either, so a paper run on
`exchange.venue = "binance-us"` works the same way as MAX: Binance.US's live bars (its WebSocket, warm-up and
gap backfill over REST, pair status followed), the local paper broker, no
key read, nothing sent. `[paper]` is required; Binance.US serves no 1s bars.

```toml
whitelist = ["BTCUSD"]
[exchange]
venue = "binance-us"
interval = "1m"
[paper]
initial_cash = "1000"    # USD, the first instrument's quote
fee = "0.0002"           # announced taker (maker 0); yours if different
slippage_bps = "10"
```

**Real orders** use the Binance spot code unchanged, pointed at
`api.binance.us` and `stream.binance.us`, behind the same three locks as
Binance (`mode = "live"`, `exchange.network = "live"`, `run --live
--i-understand`). The keys come from `BINANCE_US_API_KEY` /
`BINANCE_US_API_SECRET` (or `key_env` / `secret_env`), never from the
binance.com variables. The books go to `data/live-binance-us.db`, apart
from Binance's. Three things differ from a Binance run:

- No user-data stream: the broker polls every working order on every bar
  (Binance's pre-stream behaviour), since the stream's subscription is
  untested on Binance.US.
- No delisting schedule watch: that is a Binance endpoint. Pair halts are
  still followed.
- No Simple Earn.

**This path has never been run against Binance.US.** The project has no
account there and Binance.US has no test environment. What is checked
(2026-12-21): public data, the WebSocket, and a signed request with a
dummy key, which Binance.US refused with `-2014` before anything else
ran. Start with the smallest order your strategy allows, and read
`trade-bot audit` after the first fills.

### OKX

With a `[paper]` section, a run on `exchange.venue = "okx"` is local paper
on OKX's live candles:
its public WebSocket (closed bars only; the bot pings after 20 s of
silence, as OKX asks), warm-up and gap backfill over REST, the local
paper broker over OKX's filters. No key is read and no order is sent
(`mode = "live"` and `--live` are refused while `[paper]` is there); 1s
bars work (OKX streams them). A pair
not `live` is refused at start, and each pair's state is read every
minute during the run: a pair OKX suspends (any state but `live`:
`suspend`, `preopen`, `test`, `rebase`, `post_only`) is halted for the
strategy and the paper broker until it is live again. A pair OKX
stops streaming mid-run (its candle subscription refused: delisted or
renamed) is halted the same way while the other pairs stream on; it is
subscribed again whenever the feed reconnects. Only every pair refused
stops the run. Checked on 2026-12-23: a 1m buy_and_hold bought on the
first live bar and filled at the next open.

```toml
whitelist = ["BTCUSDT"]
[exchange]
venue = "okx"
interval = "1m"
[paper]
initial_cash = "1000"    # USDT, the first instrument's quote
fee = "0.001"            # Regular-user taker (maker 0.0008); yours if lower
slippage_bps = "5"
```

Without `[paper]` the run sends orders to OKX, spot in `cash` mode, the
Binance spot way: each order journaled before it is sent, client order
ids `tb<run tag>o<N>` (OKX takes letters and digits only), every working
order and its fills polled at each event, books per network
(`data/<network>-okx.db`), reconcile at start and at exit, the bot's
orders the books don't know refused at start (`--cancel-orphans`), the
books never above the account's cash balance (checked at start and once a
minute while idle), one bot per symbol of one account. `run --paper`
(network `testnet` or `demo`) trades OKX demo trading: every request
carries `x-simulated-trading: 1`, and the candles and filters are demo
trading's own (its order book is not production's). OKX's caps of 500
pending orders and 100 stop (TP/SL) orders per pair are checked before
sending, in paper too. Real money takes all
three locks: `mode = "live"`, `exchange.network = "live"`, `run --live
--i-understand`.

Keys from the environment only: `OKX_API_KEY`, `OKX_API_SECRET`,
`OKX_API_PASSPHRASE` (or `key_env` / `secret_env` / `passphrase_env`). A
demo trading key (created under Demo Trading, "Demo Trading API") works
only with `--paper`, a production key only live; the start checks the key
(`/account/config`: trade permission, account mode spot or futures, which
trade spot in cash mode) before anything else. Market orders: by base
size, or a quote budget for buys (rounded down to 8 decimals), always
with `banAmend` (OKX would otherwise shrink an order the balance can't
cover and fill the rest silently); limit GTC / IOC / FOK. Stops are OKX
algo orders (`conditional`, stop-loss leg only, triggered by the last
price; client id `tb<run tag>S<N>`): stop-market (a market order once
triggered) and GTC stop-limit (IOC/FOK stop-limits are refused before
sending), polled as algo orders until they trigger and then as the order
they placed; cancelled, reconciled and refused as orphans like the rest.
Regular orders carry the run tag as OKX `tag`, and OKX cancels them 60 s
after the bot stops renewing its tag timer (`cancel_after_secs`, see the
dead-man's switch above); stops carry no tag and stay.
Unlike paper: OKX refuses a stop already through the last price (a buy
stop below it, a sell stop above it; a rejection the strategy sees), may
place a triggered order smaller than asked when the balance falls short
(the books follow the fills), and holds nothing back for an untriggered
stop. Not built: maker rebates and fees in a third currency (the run
stops on one). Read from OKX's v5 docs on 2026-12-24; not yet run against
demo trading with a demo key, never with real money.

```toml
whitelist = ["BTCUSDT"]
[exchange]
venue = "okx"
network = "demo"         # run --paper: OKX demo trading
interval = "1m"
# key_env = "OKX_APIKEY"; secret_env = "OKX_SECRET"; passphrase_env = "OKX_PASSWORD"
```

`trade-bot audit` reads an OKX run's books too: each coin's holding
against the account's `cashBal`, stored trades against OKX's 3-month
fills history, fills of the bot's own orders (a triggered stop's placed
order included) that the books lack.

### Bybit

A run on `exchange.venue = "bybit"` is local paper on Bybit's live
candles: its public spot WebSocket (closed bars only; the bot sends
`{"op":"ping"}` every 20 s, as Bybit asks), warm-up and gap backfill over
REST, the local paper broker over Bybit's filters. No key is read and no
order is sent: the bot has no signed Bybit client, so `mode = "live"` and
`--live` are refused. `[paper]` is required; no 1s bars (Bybit has none).
Without `[paper] fee` each pair pays its published VIP 0 rate (see the
backtest section). Each pair's listing is read every minute during the
run: a pair Bybit stops listing (it shows spot pairs only while
`Trading`) is halted for the strategy, and its orders refused. A pair
whose candle subscription Bybit refuses mid-run is halted the same way
while the others stream on, and subscribed again whenever the feed
reconnects; only every pair refused stops the run. Checked on
2026-12-24: a 1m buy_and_hold bought on the first live bar and filled at
the next open.

```toml
whitelist = ["BTCUSDT"]
[exchange]
venue = "bybit"
interval = "1m"
[paper]
initial_cash = "1000"    # USDT, the first instrument's quote
slippage_bps = "5"       # fee omitted: 0.1% on crypto pairs (VIP 0)
```

### Hyperliquid

A run on `exchange.venue = "hyperliquid"` is local perp paper on
Hyperliquid's live candles and funding: no key, no wallet, nothing sent
but public info requests; `mode = "live"` and `--live` are refused.
`[paper]` and `[perp]` are required (leverage refused above the coin's
maximum, cross refused on an isolated-only coin). Candles are polled over
REST 3 s after each bar closes (the WebSocket pushes only the forming
bar, and its last push before the close can miss the final trade); a
minute without a trade is filled flat at the last close with no volume,
as Hyperliquid's own history does. Funding is polled every 5 minutes and
valued at the oracle price then. A coin Hyperliquid delists is halted for
the strategy. No 1s bars.

Liquidation is checked on the mark price, as Hyperliquid does it, but
Hyperliquid publishes no mark bars, so the bot samples the live mark over
the WebSocket (`activeAssetCtx`, pushed about once a second; the mark
itself changes about every 3 to 4 seconds) and builds each bar's mark
open/high/low/close from the samples, delivered just before the trade bar.
A bar not watched from its open to its close (the run's first bar, a
reconnect, more than 10 s without a push) is checked on its trade range
instead, with a warning. The sampled range can only be narrower than the
venue's: a mark value that lasted less than a push gap is missed, so paper
can miss a liquidation Hyperliquid would make, never the reverse. Samples
are stamped by your clock on arrival: keep it synced. Checked on
2026-12-26 (1m sma_long_short on BTC): the first bar fell back to its
trade range, each later bar's mark bar arrived just before it. Checked on 2026-12-25: a 1m sma_long_short on
BTC bought on a live bar and filled at the next open, fee 0.045%.

```toml
whitelist = ["BTC"]
[exchange]
venue = "hyperliquid"
interval = "1m"
[paper]
initial_cash = "1000"    # USDC
slippage_bps = "2"       # fee omitted: base tier 0.015% / 0.045%
[perp]
leverage = 2
margin = "isolated"
```

### Alpaca

A run on `exchange.venue = "alpaca"` is local paper on Alpaca's IEX bars,
the ones a backtest is fetched with: the bot polls Alpaca's bars endpoint
35 s after each bar boundary (hourly for 4h and 1d bars, whose day closes
at New York midnight), warms up `history_len` bars first, and trades
against the local paper broker over Alpaca's filters. Polling, not
Alpaca's WebSocket: the stream has minute bars only, goes silent whenever
the market is closed, and the free plan allows one connection, which
another app on the key may hold. The key is still needed (keys from
`ALPACA_API_KEY_ID` / `ALPACA_API_SECRET_KEY`, or `exchange.key_env` /
`secret_env`), but no order is sent: `mode = "live"` and `--live` are
refused. `[paper]` is required; `[alpaca]` is optional (`account`, the
key's account, default `"paper"`; `splits_file`; `dividend_tax`, default
`"0.3"`). Known splits and the listed dividends are booked as in a
backtest. Market hours aren't reported to the strategy: an order fills at
the next bar's open, pre-market included, as in a backtest. Halts and
delistings aren't followed during the run (an inactive or untradable
asset is refused at start). Never run against Alpaca by this project.

```toml
whitelist = ["SPY"]
[exchange]
venue = "alpaca"
interval = "1d"
[paper]
initial_cash = "10000"   # USD
slippage_bps = "2"
slippage_extended_bps = "6"
```

### Paper books on disk

The local paper runs (MAX, Binance.US, OKX, Bybit, Alpaca, Hyperliquid,
Binance USDⓈ-M paper, eToro CFD paper) keep their books in memory by
default: a restart, a reboot or a crash starts the bot flat again from
`initial_cash`. To keep a paper bot going for weeks, put them on disk:

```toml
[paper]
initial_cash = "10000"
slippage_bps = "5"
persist = true    # books in data/paper-<venue>[-<name>].db (or db.url)
```

Every event's fills, funding, dividends, the cash balance or futures
wallet, each isolated position's margin and the last prices are written
in one transaction; a failed write stops the run. At the next start the
bot carries on from them, strategy state included, with the read-only
API over those books. What does not carry over:

- **Working orders.** A restart starts with none, as a run with real
  orders cancels its leftovers at start. The strategy places them again.
- **Another `initial_cash`.** Changing it on existing books is refused;
  set it back, or start new books with another `name` or `db.url`. The
  same goes for a position outside the whitelist and for other leverage
  or margin mode under an open position. Fee and slippage may change: they
  apply to fills from then on.

The books are checked before they are used: the trade log must replay to
the stored positions and the saved cash must add up with them, else the
run refuses to start. The database is stamped `paper`, so it is never
opened as testnet, demo or live books.

### Auditing the books

`trade-bot audit` checks a run's books after the fact (or while it runs),
read-only: it sends GETs and nothing else, and never writes to the
database.

```bash
trade-bot audit --config config/my.local.toml        # the config's books, its keys
trade-bot audit --config my.toml --db sqlite://old.db  # another database
trade-bot audit --config my.toml --books-only          # don't read the account
trade-bot audit --config my.toml --env-file ~/.trade-bot.env  # keys from the service's file
```

- **Books against themselves.** Every stored trade and funding payment is
  replayed from flat; the result must equal each stored holding exactly.
  A difference means a holding was written outside the ledger or a row
  was edited.
- **Paper books** (`[paper] persist`). Offline, no key: the replay above
  with the instruments the run saved, then the saved cash, wallet and
  margins must add up with the holdings.
- **Binance spot.** The holdings of each coin, summed over its pairs, are
  compared with the account's balance (free + locked). The books may hold less, since the account can hold coins the
  bot didn't buy, but never more. Every stored trade must be in Binance's
  trade history with the same side, quantity, price, fee and time. Every
  Binance trade of the bot's own orders must be in the books. Orders older
  than the oldest stored trade are looked up one by one (up to 200).
- **Binance USDⓈ-M.** The same trade check. The position must equal
  Binance's exactly. Every stored funding payment must be in Binance's
  income history with the same amount, and every payment there must be in
  the books.
- **eToro.** Each open position in the account is matched with the books'
  units for that position, one by one. Each position the books closed must
  be in eToro's trade history with the same units. Close fees can't be
  checked (eToro's history has none); closes booked with fee 0 are listed.

Exit status 1 on any error. Notes (orders in flight, other people's trades
on the account) don't fail it. An old database is refused until
`--migrate` brings its schema up to date (schema only, as `run` would). Trade
history is read from the oldest stored trade, up to 50,000 trades per
instrument. Binance keeps about three months of income history: older
funding payments are a note. Cash (USDT, USD) isn't audited: the books
count coins and positions, not the account's cash, which deposits,
withdrawals, Earn and other bots move too.

To run it on a schedule, add a cron line (here hourly, logging only
failures to syslog):

```sh
0 * * * * cd ~/bot && trade-bot audit --config config/config.toml --env-file ~/.trade-bot.env > data/audit.log 2>&1 || logger -t trade-bot "audit failed: see ~/bot/data/audit.log"
```

### Explaining a decision: replay

`trade-bot replay` answers "my bot bought at 03:00 yesterday: why?". It
replays the run's bars from the cache through the same engine loop the run
used, starting from the positions its books held, and prints every
decision around the time asked: the bar, the fills that landed before the
strategy ran, its position, the lines it decides by (an SMA and its band,
an RSI: what the dashboard chart draws), each signal, what risk made of it
(the order, with the price it was sized at and the units a budget buys
there, or the refusal and its reason) and the model's fill. Then it holds
the replay against the books: the same order at the same event is
*reproduced*; anything else is reported where it parts, never hidden.

```sh
trade-bot replay --config config/my.local.toml --at 2026-12-28T03:00 --cash 1000
trade-bot replay --config my.toml --at tb1abc-o-3       # an order's client id from the books
trade-bot replay --config my.toml --at 2026-12-28 --window-bars 48 --all   # every bar, not only eventful ones
trade-bot replay --config my.toml --at 2026-12-28T03:00 --cash 1000 --json
trade-bot replay backtest --strategy sma_trend --params p.toml --symbol BTCUSDT \
  --from 2024-01-01 --to 2024-06-01 --slippage-bps 5 --at 2024-03-04T12:00
```

A time picks the last decision at or before it: a buy filled at the 03:00
open was decided on the bar closing at 02:59:59.999. `--window-bars` (24)
bars are replayed with decisions before it, after the usual warm-up; the
positions at the window's start are folded from the books' trades (splits
and funding included). It reads the books read-only and the cache only:
fetch-data the run's symbols and interval first. The model's fill needs a
slippage: `[paper] slippage_bps`, else `--slippage-bps`. A venue run's
cash isn't in its books, so `--cash` is required there; a paper run's comes
from its books (initial cash plus what its trades moved).

Sample (the sma_trend test fixture; the books' buy filled at 112.30):

```
1970-01-01 03:59:59.999 UTC  <== asked
  event     bar binance:BTCUSDT 1h opened 1970-01-01 03:00 UTC: O 110 H 110 L 110 C 110 volume 1
  position  binance:BTCUSDT flat
  lines     sma 103.33333333
  signal    submit buy binance:BTCUSDT budget 1009.08 quote market
  order     o-1 accepted: buy binance:BTCUSDT budget 1009.08 quote market; last close 110, reference 110 (close on tick against the trader), ≈ 9.17345 units there; the broker sizes the budget again at the fill price; filters passed: lot 0.00001, tick 0.01, min qty 0.00001, min notional 5
1970-01-01 04:59:59.999 UTC
  event     bar binance:BTCUSDT 1h opened 1970-01-01 04:00 UTC: O 112 H 112 L 112 C 112 volume 1
  fill      o-1 buy binance:BTCUSDT 9 @ 112.12 fee 0.009 base (taker) at 1970-01-01 04:00:00.000 UTC
  ...
against the books:
  reproduced     1970-01-01 03:59:59.999 UTC order o-1 = tb1-o-1: buy binance:BTCUSDT decided at the same event
  DIFFERS        1970-01-01 04:00:00.000 UTC fill of tb1-o-1: books 9 @ 112.3, fee 0.009 base; replay 9 @ 112.12, fee 0.009 base (the fill model, not the venue)
```

What it can't tell you, printed with every replay:

- fills are the paper fill model's (next open plus slippage), not the
  venue's: a decision and its fill are judged apart, and a live fill's
  price, parts and time are expected to differ;
- strategy state starts fresh at the window (the books keep only the
  latest saved state), as after a restart without state: a stateful
  strategy may decide differently until it rebuilds; widen the window;
- bars come from the cache, not the live feed: a bar the run missed
  (outage) or got late is replayed as cached;
- orders working at the window's start aren't carried in (as a restart's
  reconcile); one filling inside the window is warned about. Guards
  (`[filings]`, `[depeg]`), the kill switch, the daily loss limit and
  Simple Earn aren't replayed; margined runs (perpetuals, CFDs) start flat only.
- the engine's own exits (delisting close-out, kill switch) aren't matched
  to the journal: their orders show as "only in books".

`replay backtest` takes the backtest's own flags plus `--at`: the same
trace for a backtest's decision, nothing to compare with. It stops a few
bars after `--at` (nothing later can change a decision up to it).

## Running as a service

To start a run at boot (or login) and restart it after a failure, install
its config as a service, run as your user: a launchd agent on macOS, a
systemd user unit on Linux.

```sh
# Keys go in a file only you can read, never in the config or service file:
printf 'ETORO_PUBLIC_KEY=...\nETORO_PRIVATE_KEY=...\n' > ~/.trade-bot.env && chmod 600 ~/.trade-bot.env

trade-bot service install --config config/etoro-demo.local.toml --env-file ~/.trade-bot.env
trade-bot service status trade-bot-etoro-demo
trade-bot service remove trade-bot-etoro-demo     # stops it (closes out) and deletes the file
```

- Run it from the directory the bot's `data/` should live in, with an
  installed or release binary (`--bin`): `cargo clean` deletes the ones
  under `target/`. `--dry-run` prints the file without installing.
- Restarted after a failure (a stalled feed, a crash), not after a clean
  stop; each start reconciles with the venue first. A tripped kill switch
  exits with code 3: systemd doesn't restart it; launchd retries once a
  minute and is refused until you clear the switch.
- An env file others can read is refused. A live config installs only with
  `--live --i-understand` typed on the install command, and then trades
  real money at every start without asking again.
- Linux: the unit starts at login; `loginctl enable-linger $USER` makes it
  start at boot. macOS: the agent starts at login. Windows: use the
  container.
- The templates are in `deploy/service/` for setting it up by hand.
- `trade-bot console` lists the installed services with their state and
  starts, stops or restarts them through the same service manager (see
  *Services on this machine* under the console).

### On a VPS (any provider)

[`deploy/vps/README.md`](deploy/vps/README.md) walks through a rented
server step by step: create it (Ubuntu 22.04+ / Debian 12+, non-US region
for Binance), paste [`deploy/vps/cloud-init.yaml`](deploy/vps/cloud-init.yaml)
as its user data or run `site/vps-setup.sh` by hand, log in as `trade-bot`,
add your keys to `~/.trade-bot.env` yourself, then `config init`,
`config check --env-file`, `service install`. The setup script creates the
user, installs the release, and enables start at boot; it never sees a key.

## Containers and Render

`Dockerfile` builds the bot (`trade-bot run --paper` by default);
`render.yaml` deploys it to Render as a background worker. Test in this
order, on testnet keys, before anything touches real money.

**1. Locally, with Docker.** Put testnet keys in `.env`
(`BINANCE_API_KEY=…`, `BINANCE_API_SECRET=…`) and a paper config in
`config/config.toml`, then:

```sh
docker build -t trade-bot .
docker run -d --name tb --env-file .env -e BOT_LOG__FORMAT=json \
  -v "$PWD/config/config.toml:/app/config/config.toml:ro" \
  -v tb-data:/app/data trade-bot
docker logs -f tb
```

| Check | How | Expect |
|---|---|---|
| Starts | `docker logs tb` | `reconciled with Binance`, then `starting` with the run tag |
| Trades | Wait for the strategy to act | `order submitted` / `fill` lines with `tb…-o-N` ids |
| Graceful stop | `docker stop -t 120 tb` | Close-out log, open orders cancelled on testnet |
| Books survive | `docker start tb` | `resuming saved strategy state`, the same positions |
| Crash | `docker kill tb`, then `docker start tb` | Startup reconcile picks up orders and fills from the downtime |
| Books add up | `docker exec tb trade-bot audit` (read-only, safe while it runs; the container's keys and config) | `audit: no errors`; exit 1 otherwise |

A fresh volume with orders still open on the account makes the bot refuse
to start (an unknown `tb…` order). That's the guard working: reuse the
volume, or, if the old one is lost, start once with `--cancel-orphans`.

**2. On Render, still testnet.** The *Deploy to Render* button at the
top (or *New > Blueprint* with this repo) reads `render.yaml`. Then, in the dashboard:
- Set `BINANCE_API_KEY` and `BINANCE_API_SECRET` (testnet keys).
- Upload your config as a *Secret File* named `config.toml`; `BOT_CONFIG`
  points at `/etc/secrets/config.toml`.
- Repeat the checks: **Logs** for startup, then **Manual Deploy** for the
  graceful stop and restart. After a redeploy you should see
  `resuming saved strategy state`: proof the disk kept the books.
- Check the books from the service's **Shell** tab: `trade-bot audit`
  (read-only; uses the service's keys and `BOT_CONFIG`).

What the blueprint settles, and why:
- **Background worker, not a web service.** The bot needs no inbound port,
  and free web services sleep when idle, which would stop trading.
- **Frankfurt region.** Binance refuses requests from US IP addresses
  (HTTP 451), and Render's other regions are in the US. Check that
  Binance serves your own jurisdiction too.
- **Persistent disk at `/app/data`.** The books must survive deploys. A
  disk also means Render stops the old instance before starting the new
  one, so two bots never trade one account.
- **`maxShutdownDelaySeconds: 120`.** Time for the close-out after
  SIGTERM; Render's default is 30 s.
- Render restarts a crashed container, so it acts as the supervisor.

Monitoring: Render keeps stdout (`BOT_LOG__FORMAT=json` for log streams to
Datadog or other services). A worker has no public address, so Prometheus
can't scrape it from outside Render. Run the collector as another service
in the same region, or ship metrics with Grafana Alloy or the Datadog
agent.

**3. Live.** Only after the testnet run behaves: live keys, a config with
`mode = "live"` and `[exchange] network = "live"`, a new disk (one database
per network), and the start command set to `run --live --i-understand` in
Render's settings. It's never in the image (invariant 7).

## Commands

`make` with no target lists them.

| Target | Does |
|---|---|
| `make check` | Format check, clippy with warnings as errors, docs, tests. Run before every commit. |
| `make fetch-data` | Cache klines (`VENUE`, `SYMBOL`, `INTERVAL`, `FROM`) |
| `make backtest` | Backtest (`VENUE`, `STRATEGY`, `SYMBOL`, `FROM`, `TO`, `PARAMS`, `FEE`, `INITIAL_CASH`, `HISTORY_LEN`; `SLIPPAGE_BPS` required) |
| `make etoro-stocks-data` | Cache daily eToro history for SPY, QQQ, AAPL, MSFT, AMZN (`ETORO_STOCKS` to change; eToro keys needed) |
| `make etoro-stocks-backtest` | Backtest the eToro stock examples against buy-and-hold SPY (`FROM`, `TO`) |
| `make run-paper` | Paper trade on the configured fake-money network |
| `make migrate-up` / `-down` / `-status` / `-fresh` | Database migrations (`DATABASE_URL`) |
| `make macro-data` / `make macro-backtest` | Market indicators + BTC 4h, then the VIX/S&P-gated trend vs the plain trend vs holding (`MACRO_FROM`, `MACRO_TO`) |
| `make console` | The local web console (script editor and backtests) on <http://127.0.0.1:9186/> |

`run` also applies pending migrations to its own database on start.
`trade-bot audit` checks a run's books against themselves and the venue
([Auditing the books](#auditing-the-books)). `trade-bot replay` explains why
a run decided what it did ([Explaining a decision](#explaining-a-decision-replay)).
`trade-bot research` writes a
stock research note ([Research notes](#research-notes)).

## Project layout

```
crates/
  core/       money types, ids, Instrument, Candle, Order, Fill, Position
  strategy/   Strategy trait, Context, registry, built-in strategies
  exchange/   Provider / MarketData / Broker traits, paper brokers (spot, perpetual),
              Binance spot + USDⓈ-M, eToro, MAX
  engine/     the event loop shared by backtest and live, risk checks
  backtest/   kline cache, BacktestProvider, report
  storage/    SeaORM repositories: trades, holdings, order journal
  api/        read-only HTTP API: status, positions, orders, trades
  cli/        the `cli` binary (`trade-bot`): fetch-data, fetch-macro, backtest, sweep, run, config, console, service, audit, replay, research
migration/    SeaORM schema migrations
strategies/   script strategies (Rhai, Lua), e.g. sma_trend.rhai, sma_trend.lua
config/       config.example.toml, examples/ (one per strategy; etoro/ for stocks),
              delistings/ (announced delistings for backtests); real configs gitignored
doc/          architecture notes
deploy/       Prometheus, Alertmanager, Loki + Alloy, Grafana (compose) and alert rules
```

## Known limitations

- Live trading: Binance spot, and Binance USDⓈ-M perpetuals (one-way mode,
  single-asset margin, market and limit orders; not yet run with real money). eToro: the real
  asset, long only, USD-priced instruments, market orders plus
  market-if-touched buys and take-profit sells (demo-tested; not yet run
  with real money). OKX spot: market, limit and stop orders (demo trading
  wired but not yet smoke-tested with a demo key; never run with real money).
  MAX, Bybit, Hyperliquid and Alpaca are paper only (Alpaca never run against the venue: no key
  at hand); Revolut X backtests only (and not
  yet run with a real key); options are planned but not implemented.
- A market-data outage longer than `exchange.max_outage_secs` (default 10
  min) stops the run. Bars missed during a shorter one are backfilled as
  history; only the newest is traded on.
- Strategy state is saved per strategy and restored only under the same
  params; changing a strategy's params (say, its coin list) starts it fresh.
- The backtest broker trades from `--initial-cash` in one quote asset and
  refuses buys it can't cover, as Binance would. A buy placed right after
  a market sell may count that sale's expected proceeds (last close); at
  the next open it fills after the sale, and if the sale raised less than
  the buy costs, the buy is dropped unfilled (live: `-2010`).
- BNB fees are valued at the BNB price in the trade's minute, an
  approximation, because Binance doesn't report its conversion rate. With
  a BNB pair whitelisted, a BNB fee stops the run (turn off fee burn).
- A spot whitelist can't hold a coin that is also another pair's quote
  (BTCUSDT with ETHBTC): the books track coins, not quote cash.
- Stock splits are known only from a committed list (`config/splits/`),
  not from the venue: a split missing from it reads as a crash in a
  backtest and stops a live run (the books no longer match the account).
  Cash dividends are replayed in backtests and booked by eToro CFD and
  Alpaca paper runs, but not in an eToro account run's books (see the
  table in [Splits and dividends](#splits-and-dividends)). Spin-offs and other
  corporate actions are not handled. A
  sell sent between a split and eToro applying it to the account would
  use the wrong scale (unmeasured: we expect eToro to adjust before the
  next session).
- MySQL is supported by the storage layer but untested.
- Rate limits use Binance's published values with 20% headroom; another
  program on the same IP is only noticed through Binance's usage header.

## Development

Every change ships with its tests and docs, and passes `make check`.
Backtest P&L paths have regression tests with hand-worked expected values.
Commits are one logical change each, with Conventional Commit subjects.
`CLAUDE.md` holds the full project rules.

CI (`.github/workflows/ci.yml`) runs `make check`, validates the
`deploy/` configs with each tool's own image, builds the container
image and starts it once, and builds `TradeBot.app` (universal, checked
as the release checks it; the zip is the run's `TradeBot-app` artifact
for 14 days), on every push and pull request. Pushing a tag `vX.Y.Z` that matches the workspace version runs
`release.yml`: it builds every platform (Linux with OpenSSL linked
statically through the `vendored-tls` feature), smoke-tests each binary,
and publishes the archives with `SHA256SUMS` as a GitHub release:
`trade_bot_<os>_<arch>.<version>.tar.gz` (`linux_amd64`, `linux_arm64`,
`darwin_arm64`, `darwin_amd64`; Windows as `trade_bot_windows_amd64.<version>.zip`),
plus `TradeBot.app` as `trade_bot_darwin_universal.<version>.app.zip` (job
`macos-app`: the two macOS archives' binaries joined by `lipo`, then
`deploy/app/build-macos-app.sh`: launcher script, binary, icon, scripts,
examples; signed ad hoc; unpacked, verified, Intel half started in CI. macOS
builds run on Intel runners, arm64 cross-compiled and checked by architecture:
GitHub's Apple-silicon pool left jobs unacquired).
*Run workflow* on the Release action builds the archives without
publishing.
`pages.yml` publishes `site/` (the project page and its Results page) to
<https://sc0vu.github.io/trade-bot/> on every push to `main` that touches it.

## License

MIT. See [LICENSE](LICENSE).

### Third-party notices

The dashboard and the console draw their charts with
[TradingView Lightweight Charts™](https://www.tradingview.com/lightweight-charts/)
5.4.0 (Apache License 2.0), vendored unmodified in
`crates/api/src/vendor/lightweight-charts/` with its `LICENSE`, TradingView's
`NOTICE` and a `SOURCE` file (npm tarball, its `dist.integrity`, the file's
SHA-256, pinned by a test). It is embedded in the binary and served from the
bot's own address: no CDN, works offline.

> TradingView Lightweight Charts™
> Copyright (с) 2025 TradingView, Inc. <https://www.tradingview.com/>

Both pages keep the chart's TradingView attribution logo (a link to
tradingview.com) and print this notice under the chart, as the library's
license asks.
