# eToro API behaviour

What eToro's public API (api-portal.etoro.com, OpenAPI v1.417.0 read
2026-11-18, rate limits from reference v1.454.0 read 2026-12-07) did when
the bot met it, beyond what its documentation says, and what the bot does
about each. Every entry carries the date it was observed; eToro changes
things without notice, so an old date is a reason to re-check, not a
guarantee. Most observations are from the demo account. Where something
here contradicts eToro's own docs, this is what the API actually answered.

Report a change you see (with the date and the account kind) as an issue:
this page is the list the bot's workarounds are judged against.

## Access and keys

| What happens | What the bot does | Observed |
|---|---|---|
| Every request, market data included, needs two keys: the application's (`x-api-key`) and the account's user key (`x-user-key`). There is no keyless data. | `fetch-data` and backtests with `--venue etoro` need `ETORO_PUBLIC_KEY` and `ETORO_PRIVATE_KEY`; a demo user key is enough for data. | 2026-11-18 |
| One user key is one account. A demo key on a real-account path answers `403 InsufficientPermissions`; demo paths carry `/demo/`. | The network picks the path (`run --paper` = demo); 401/403 is a credentials error that stops the run. | 2026-11-18 |
| Cloudflare refuses requests with a default HTTP client User-Agent (error 1010). | Sends its own User-Agent, on REST and on the WebSocket. | 2026-11-18 |
| `x-request-id` is eToro's idempotency key: a resent request with the same id is not placed twice. | Every request gets a fresh UUID; a retry after a dropped connection reuses it. | 2026-11-18 |
| A connection dropped before eToro answers, about once an hour on the demo account. | Retried twice (0.5 s, 1 s), same request id. An HTTP answer is never retried. | 2026-11-18 |

## Rate limits

| What happens | What the bot does | Observed |
|---|---|---|
| Limits are per user key per 60 s, per kind: market data 120, execution 20, and account information split by path (order lookups 60, portfolio 60, eligibility 20, what-if costs 20, everything else 60). | One budget per kind, 80% of eToro's figure (`exchange.rate_budget`). Several processes on one key share eToro's limit but not the bot's budget: keep them few. | reference v1.454.0, 2026-12-07 |
| A burst at startup got `429` although it stayed under the minute's budget: eToro also counts something shorter. | At most one request a second per kind, on top of the minute budget; symbols are resolved in batches of 50 (lookup, eligibility and rates each take a list). | 2026-11-19 |
| `RateLimit-Remaining: 0` comes with `RateLimit-Reset` seconds. | That kind waits out the reset, even when another process spent it. | 2026-11-19 |
| `429` carries `Retry-After` (not always). | Waits it (else 60 s) and resends with the same request id, three tries at most; then the run stops. | 2026-11-19 |

## Instruments

| What happens | What the bot does | Observed |
|---|---|---|
| The instrument search matches by prefix; only `/api/v2/market-data/instruments?symbols=` matches exact symbols (case-insensitive). | Resolves symbols by the exact lookup; an unknown one is an error. | 2026-11-18 |
| No tick size and no unit step are published. | Prices to 1e-8 (assumed); units to 1e-6, the decimals every position eToro opened carried (BTC, ETH, AAPL). The minimum is the eligibility's `minPositionExposure`. | 2026-11-18 |
| Instruments priced in other currencies (BARC.L in pence at a conversion rate of 0.013219, 7203.T in yen) sit beside USD ones. | Refused at start: orders, fees and books are in USD. | 2026-11-18 |
| US stocks carry `requiresW8Ben`; a real account without the W-8BEN tax form on file can't trade them. | Refused at start on a real account unless `[etoro] w8ben_signed = true`. The demo account is exempt. | 2026-11-18 |
| `isExchangeOpen` is not "can trade now": it is false for BTC around the clock. `isCurrentlyTradable` is. | Polls `isCurrentlyTradable` every minute and turns changes into market-session events. | 2026-11-18 |
| A plain US symbol (`AAPL`, `SPY`) is eToro's 24/5 session (Sunday 20:05 to Friday 16:00 New York, paused 19:50–20:05 and 03:50–04:05); `.RTH` (`AAPL.RTH`) is the regular session, a separate instrument with its own positions. Overnight spreads are much wider (AAPL about 19 bps against about 1 bp at the regular close). | Both can be whitelisted. Backtests and paper runs take a slippage rate per US session (`--slippage-extended-bps`, `--slippage-overnight-bps`). | 2026-12-07 |
| `.RTH` history starts mid-2023; plain symbols have daily bars from August 2018 (AAPL hourly from 2011). | Nothing; pick the window accordingly. | 2026-12-28 |
| `AAPL.24-7` (weekend prices) exists. | Not checked; untested with the bot. | 2026-12-07 |

## Candles

eToro has two candle endpoints. The date-range one
(`/api/v1/data/instruments/{id}/candles`) is what `fetch-data` caches;
the recent one (`/api/v1/market-data/instruments/{id}/history/candles/desc/{interval}/{n}`)
is what a live run polls.

| What happens | What the bot does | Observed |
|---|---|---|
| The date-range endpoint is loaded once a day: its newest bar is about a day old. It serves the bid side, prices as exact strings, at most 2000 rows a page. | Used for history only, paged by date. | 2026-11-18 |
| The date-range endpoint answered `503` with `DEPENDENCY_UNAVAILABLE` for every symbol and interval, all day. | `fetch-data` falls back to the recent endpoint on any 5xx, for daily and hourly bars only (verified identical below; 4h not): its newest 1000 bars (about four years daily, six weeks hourly), restamped like the live feed, in the same cache format. A note per symbol says how far back it reached; older bars wait for the date-range endpoint, and a later `fetch-data` fills the head as usual. A fallback that would leave a gap after already cached bars is refused, nothing written: after cached bars it is kept only if its oldest bar is the last cached one or older (overlap), or the very next bar; one starting later (say on Monday after a cached Friday) can't show whether bars in between are missing, and waits. | 2026-12-27, 2026-12-28 |
| The recent endpoint is current to the minute, includes the still-forming bar, serves at most 1000 rows, and prices as JSON numbers. | Drops the forming bar; reads every number from its text, never through a float. | 2026-11-18 |
| The two endpoints stamp the same daily bar differently: the date-range one at its 17:00 New York open (21:00 UTC in summer, 22:00 in winter), the recent one at 00:00 UTC of the day the bar ends. All four prices are identical (SPY, AAPL, AAPL.RTH, BTC: 1000 daily bars each, both clock changes every year since 2022). Hourly bars agree as served. The still-forming newest daily row is labelled the same way (SPY and BTC at 13:31 UTC on Monday 2026-12-28: `2026-12-28T00:00:00Z`). | Restamps each recent daily bar to the 17:00 New York open (`etoro::market::daily_open`), so a live run and a backtest see the same bars at the same times; a label not at midnight is refused rather than guessed on a row that could be a closed bar. A row labelled inside the bar forming at the poll (or later) is that forming bar, dropped anyway: an odd label there is dropped with a debug log, not an error that would fail every poll. 4h bars of the two endpoints were never compared. | 2026-12-28 |
| WebSocket topic `candle:<id>` is refused as invalid; `instrument:<id>` streams bid/ask only. | Bars are polled over REST a few seconds after each interval boundary. | 2026-11-18 |
| A closed market produces no bar (not an empty one). | Not treated as a stall; a series is cut as delisted only after 120 h without a bar. | 2026-11-20 |
| Volume is often `null` (crypto), and daily volume figures are unreliable; no quote volume at all. | Volume `null` is read as 0, quote volume is 0, so `avwap` makes no decision on eToro. | 2026-11-18 |
| History is not split-adjusted, and bars near a split mix scales (NVDA 2024-06-06: 1205 then 121; single AAPL bars in 2019–2020 at a quarter of the price). | Splits are replayed from `config/splits/etoro.toml`; moves over 30% are warned before every backtest. | 2026-11-18 |
| History is not dividend-adjusted either (MSFT/AAPL regular-hours closes against Nasdaq's unadjusted closes: a flat ratio while 2.7% was paid). | Dividends are replayed from `config/dividends/etoro.toml` and the lists `fetch-data` caches. | 2026-12-17 |
| eToro lists stock dividends from 2010, amounts split-adjusted to today's share count and rounded to 4 places; nothing for ETFs or `.RTH` twins; a dividend appears only after its ex-date has passed (PCAR's was missing the day before). | Amounts are scaled back by the split list from 2020 on; ETF distributions are committed by hand (SPY, QQQ, TLT, IEF, EFA, GLD); a live run books a late-listed dividend when it appears, with a warning. | 2026-12-17, 2026-12-18 |

## Orders

| What happens | What the bot does | Observed |
|---|---|---|
| eToro is a broker: an order is accepted first and executed later; a buy opens a position, a sell closes positions. A late refusal (minimum, closed market) arrives asynchronously. | Polls each order to its outcome; a terminal refusal drops it unfilled with a warning. | 2026-11-18 |
| An order looked up by its request id answers 404 on demo. | Looks up by the `orderId` of the submit answer. | 2026-11-18 |
| A market-if-touched (`mit`) order above the market waits for a rise, like a buy-stop. | A limit buy at or above the last close is sent as a market order; below it, as `mit`. | 2026-11-18 |
| A triggered `mit` runs as a new order: its own lookup stays at status 12 for ever, it leaves the portfolio's order list, and the execution order's lookup answers the `mit`'s id as its `orderId`. | Matches each unseen position's `orderID` to the waiting `mit`; five settles without a match = ended unfilled. | 2026-11-18 |
| `limitIOC` ignored its limit: a buy limited 3% below the ask filled at the ask. | Immediate-or-cancel and fill-or-kill limits (and stops) are refused, in backtests too. | 2026-11-18 |
| Every stock order costs $1 on demo (a $20 round trip paid $2); ETFs nothing (SPY: no fee line, a real buy charged 0); crypto 0.99%. The fee is added on top of a buy's amount. The what-if costs endpoint prices buys only. | `fetch-data` caches the fee from two what-if buys ($1,000 and $10,000: the same fee = per order, ten times = a rate); a sell is assumed to cost the same. | 2026-11-18, 2026-12-21 |
| A partial close deducting less than about $10 is refused asynchronously (error 776, `MinPositionAmount`); one leaving less than $1 is refused too. | Refused before sending; a close that would leave less than $1 closes the whole position. | 2026-11-18 |
| The close-position endpoint refused every body ("ExternalOperationData should be not null", a field its docs don't list). It worked again the next day; whole and partial closes rechecked. | Nothing to do: the bot reports the venue's refusal as a rejection. | 2026-12-07, 2026-12-08, 2026-12-14 |
| A take-profit edit (`PATCH` positions) answers 202 and is applied asynchronously; a refusal arrives on the WebSocket (e.g. 1053, a take-profit below a long's market). | Confirmed by the stream or by reading the position's rate; refused = dropped. | 2026-11-18 |
| An order kept while the market is closed waits (status 11, `WaitingForMarket`) and fills at the open. | Orders are allowed while closed; backtests fill them at the next open, the same place. | 2026-11-20 |
| A market buy of a plain US symbol at night fills at once as the real share. | Nothing special. | 2026-12-07 |
| An HTTP error answer to an order: 401/403 credentials, 429 rate limit, other 4xx a refusal, 5xx unknown (it may still be placed). | 401/403 and 429 stop the run; other 4xx is a rejection the strategy sees; 5xx leaves the journal row open and stops the run, and the next start's reconcile decides. | 2026-11-18 |

## Fills, fees and history

| What happens | What the bot does | Observed |
|---|---|---|
| A close's fee is reported only on the private WebSocket (`wss://ws.etoro.com/ws`, an `OrderEvent` message, a name the docs don't use), not over REST. | The broker keeps the stream open (heartbeat ~30 s; reconnect after 90 s of silence); without it a close's fee is derived from units, rate and proceeds. | 2026-11-18 |
| Trade history reports `fees` 0 and `netProfit` as the price gain only (20 demo closes). | A close booked from history (a stop loss or a close made in the app) has fee 0, with a warning; `audit` notes it. | 2026-12-03 |
| Trade history pages hold 20 rows unless asked otherwise, and a window spans at most 364 days. | Asks `pageSize` 500 and reads every page. | 2026-12-03 |
| A partial close becomes a child position carrying `parentPositionId` (else the parent's opening `orderId`). | Books and audit count the child against its parent. | 2026-12-14 |
| eToro adjusts a position's units for a split at a time of its own (not measured). | Books and account may differ by exactly the split ratio for 7 days after the split. | 2026-11-18 |
| Quotes (`/api/v2/market-data/rates`) are `realtime` on demo and real keys alike; the what-if costs endpoint's spread line matches the quoted spread within cents. | Quotes feed the dashboard's marks only, never a decision. | 2026-12-07 |

## CFDs

| What happens | What the bot does | Observed |
|---|---|---|
| A short is a `sellShort` CFD at leverage 1, market only, with a mandatory stop loss; eToro caps the stop at 1.5× the entry. | Asks for twice the last close (eToro caps it). | 2026-12-17 |
| A CFD is closed when its loss reaches 50% of its own margin (UK T&C 7.4–7.5); 0.15% fee each way; no overnight fee on an easy-to-borrow short at 1x. | Modelled in backtest and paper (`--cfd`, `[etoro] cfd = true`); leverage above 1 refused (overnight fees unmodelled). | 2026-11-23 |
