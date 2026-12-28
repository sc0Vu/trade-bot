# Venue capability matrix

What each venue supports in this bot, and what has actually been run
against it. "Implemented" means the code exists and is tested against
canned venue replies; "verified" means it was run against the venue
itself, on the date given. Dates are when the check was made; a venue can
change after that.

**Nothing has been run with real money on any venue.** Real-money orders
need `mode = "live"`, `exchange.network = "live"` and `--i-understand`
(the three locks in the README's [Safety model](../../README.md#safety-model)).

| Venue (asset class) | History: `fetch-data` / `backtest` | Live data feed | Local paper | Venue demo / testnet orders | Real-money orders implemented | Verified on demo | Verified with real money |
|---|---|---|---|---|---|---|---|
| Binance spot (`binance`) | yes, keyless | yes (WebSocket + REST backfill) | no [1] | yes: testnet, Demo Trading | yes | yes: `audit` matched five spot books with the account, 2026-12-03 [2] | no |
| Binance USDⓈ-M perpetuals (`binance-usdm`) | yes, keyless; funding, mark bars; brackets need a key | yes (WebSocket + REST backfill) | yes | yes: futures demo / testnet (one book) | yes | yes: `sma_long_short` 1m 2x isolated, books = Binance, 2026-11-17; algo stops 2026-11-18 | no |
| Binance.US (`binance-us`, spot) | yes, keyless (checked 2026-12-21) | yes (WebSocket + REST backfill) | yes (smoke 2026-12-21) | none exists | yes | no: no demo exists; only a dummy-key start (`-2014`) [3] | no |
| OKX spot (`okx`) | yes, keyless | yes (WebSocket + REST backfill) | yes (smoke 2026-12-23) | implemented: OKX demo trading | yes | no: never sent an order (keys at hand answered 50119, not demo keys, 2026-12-24) | no |
| eToro, real asset (`etoro`: stocks, ETFs, crypto; long only, 1x) | yes, needs a key (demo key works) [4] | yes (REST poll) | no [5] | yes: eToro demo account | yes | yes: round trip + `sma_trend` 1m, books = account, 2026-11-18; overnight `AAPL` buy 2026-12-07; partial close 2026-12-14 | no |
| eToro stock CFD (`etoro`, `cfd = true`; 1x) | yes (`backtest --cfd`) | yes (eToro feed) | yes (smoke 2026-12-07) | yes: `cfd_fills = "venue"` on the demo account | yes | yes: `sma_long_short` 1m AAPL, short + restart + cover, books = account, `audit` clean, 2026-12-17 | no |
| MAX (`max`, spot) | yes, keyless | yes (WebSocket + REST backfill) | yes | none exists (no testnet) | no: never sends MAX an order | n/a; market filters (REST vs WebSocket) checked live 2026-10-28 | no |
| Bybit spot (`bybit`) | yes, keyless | yes (WebSocket + REST backfill) | yes (smoke 2026-12-24) | no (no signed client) | no | n/a | no |
| Hyperliquid perpetuals (`hyperliquid`) | yes, keyless; funding, margin tiers; no mark history | yes (REST poll + mark sampled over WebSocket) | yes (smoke 2026-12-25) | no (no signed client) | no | n/a | no |
| Alpaca US stocks (`alpaca`) | implemented, needs a key [6] | implemented (REST poll) [6] | implemented [6] | no | no | no: never run against Alpaca | no |
| Revolut X (`revolut-x`, spot) | implemented, needs a key [7] | no (no WebSocket; runs refused) | no | no (no sandbox) | no | no | no |

Notes:

1. Binance spot "paper" means the venue's own fake money (testnet or Demo
   Trading, `run --paper`), not the local paper broker.
2. Pair-status polling was checked on demo 2026-11-17. The read-only
   `audit` command checked five spot books, an eToro book and a
   USDⓈ-M book after an 8-minute run on 2026-12-03.
3. Binance.US has no testnet and the project has no Binance.US account:
   the order path shares Binance spot's code (US hosts, own books) but has
   never placed an order.
4. eToro serves data only to a keyed account. When its history endpoint
   fails, `fetch-data` falls back to the newest 1000 daily or hourly bars.
5. A non-CFD eToro run under `run --paper` uses eToro's demo account, not
   the local paper broker.
6. Alpaca: only canned HTTP replies, never a real key. Bars are IEX, raw
   (unadjusted); splits and dividends are replayed from committed lists.
   No orders are built.
7. Revolut X: a dummy key was refused (401, 2026-12-21); never run with a
   real key.

Bars from another source (`--source tiingo|alpaca`) replace only a
backtest's prices on eToro and Alpaca; they are not a venue.

Keep this table in sync with CLAUDE.md, the README and
`site/index.html` whenever a venue gains a capability or a check is run.
