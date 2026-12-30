# CLAUDE.md

## Project
Rust trading bot. First venue Binance (crypto spot); multi-venue, multi-asset by design so equities follow without rewrite.
Event-driven, strategy-pluggable, backtester runs **same** strategy code as live. v1 scope: paper/backtest-correct on crypto spot; real
orders gated behind explicit config.

Scope ladder (build in order, don't foreclose later rungs):
**v1: crypto spot now → US equities next. v2: options & perpetual futures.**
Domain split so equities/options/perps *can* slot in.
**USDⓈ-M perpetuals in progress (owner, 2026-11-17)**, spot unchanged. Perps
break "owned inventory" — signed positions, funding payments (recurring cash
flow), mark-to-market unrealized PnL, broker-initiated liquidation.
`Position`-model change, not just new `AssetClass` variant — built bottom-up
(core → margin → paper/backtest → data → strategy API → live), each step
correct and tested before the next; no live perp orders until margin and
liquidation are modelled. Partial margin accounting that looks working is
worse than none. Plan + status: PROGRESS.md.

Built with Claude Code. Owner reasons from first principles: on design choice, name governing constraint (fees, latency, lookahead,
precision, settlement), don't copy other bot. Don't take strategy's stated edge at face value — derive why it holds or not after costs.

## Non-negotiable invariants
Correctness, not style. Task violates one → stop, flag.
1. **Money is `rust_decimal::Decimal`.** Never `f64`/`f32` for price, quantity,
   balance, fees. Binary float silently loses cent fractions, compounded
   over thousands of trades. Wrapped in unit newtypes `Price`, `Qty`,
   `Notional` (no bare-`Decimal` money); `Qty * Price` deliberately absent —
   unit conversion only via `Instrument` (invariant 4). Serde reads them
   only as strings: TOML/JSON number → float before `Decimal` sees it.
2. **No lookahead.** Strategy reads market data only up to and including
   current event. Never index future bar. *Why* engine
   event-driven, not vectorized over full DataFrame.
   Checked by `backtest::check_lookahead` (any strategy; run per built-in in
   `crates/backtest/tests/lookahead.rs`): rewrite all candles after t →
   every decision (order accepted / signal refused, via a recording
   wrapper) and fill up to t's close must be identical; decisions catch a
   one-bar peek that fills only after t. `future_mattered` false = vacuous.
3. **Backtest == live.** `Strategy` trait and engine loop shared.
   Backtest swaps only provider (data feed + broker). Change makes
   backtest and live diverge in strategy-visible behavior → change wrong.
4. **Asset-class math lives in `Instrument`, not in `Broker` or `Strategy`.**
   Notional, settlement, multiplier, expiry belong to instrument. Broker
   submits orders, reports fills; never values one.
5. **A strategy's only window to the world is `Context`.** Position, rolling
   history, params, submit-order — never direct handle to broker, provider,
   network. Lets strategy-import mechanism evolve (registry →
   script → wasm) without touching strategy code.
6. **Secrets via env only.** API keys from env vars named in config; never
   hard-code or commit. `.env` and `config/*.local.toml` gitignored.
7. **Safe by default.** Default mode paper against testnet. Live
   requires `mode = "live"`, `exchange.network = "live"`, AND explicit
   `--i-understand` run flag. Three locks — mistake spends real money.

## Architecture
One-way data flow. Strategy pure decision; provider only thing
differing backtest vs live.

```
Provider (BinanceSpot | Alpaca | Backtest) ── supplies ──> MarketData + Broker
         │
MarketData ──MarketEvent──> Engine loop ──> Strategy.on_event() ──Signal──> Risk ──Order──> Broker
                                   ▲                                                           │
                              Context (position, rolling history, params) <────────Fill───────┘
                                                                                         └─> Storage (SeaORM)
```

**Provider** = venue + capabilities. Mints `MarketData` feed and
`Broker`, declares served asset classes, so engine
rejects equity strategy on crypto-only venue before trading:

```rust
#[async_trait] trait Provider {
    fn id(&self) -> &str;
    fn asset_classes(&self) -> &[AssetClass];           // Spot now; UsEquity later
    async fn market_data(&self) -> Result<Box<dyn MarketData>>;  // live connect can fail
    async fn broker(&self) -> Result<Box<dyn Broker>>;
    async fn resolve(&self, q: &InstrumentQuery) -> Result<Vec<Instrument>>; // reference data; unknown id = error
}
```

**Instrument** carries asset-class math (invariant 4). v1 implements
`Spot` only; enum leaves room for `UsEquity` (later `UsOption`) without
reshaping callers:

```rust
enum AssetClass { Spot, UsEquity /*, UsOption (deferred) */ }

struct Instrument { id: InstrumentId, class: AssetClass, /* base/quote, tick, lot, min_qty, min_notional */ }
impl Instrument {
    fn notional(&self, qty: Qty, price: Price) -> Notional;   // qty*price now; *multiplier for options later
    fn qty_for(&self, n: Notional, price: Price) -> Result<Qty, FilterError>;
    fn settlement(&self) -> Settlement;                        // Instant for spot; T+1 for US equity
    fn round_qty(&self, q: Qty) -> Qty;                        // toward zero, to lot
    fn round_price(&self, p: Price, side: Side) -> Result<Price, FilterError>; // toward passive side, to tick
    // round by remainder (x − x % step: never overflows, step's scale); past Decimal's range →
    // FilterError::Overflow (also qty_for / price_for / checked_notional / check_order /
    // market_price); notional stays infallible (panics past ~7.9e28; orders pass check_order first)
    fn check_order(&self, q: Qty, p: Price) -> Result<(), FilterError>; // venue filters
    fn market_price(&self, reference: Price, side: Side) -> Result<Price, FilterError>; // to tick against trader
    fn check_market(&self, q: Qty, reference: Price, side: Side) -> Result<(), FilterError>;
    // market order sends no price: check at market_price, never raw close (history
    // under today's filters is off tick → raw check called every holding unsellable)
    fn average_price(&self, history, now: Timestamp) -> Option<Price>; // band's avg, estimated:
    // Σquote/Σbase of candles closing in last avg_minutes (venue averages trades)
    fn check_band(&self, p: Price, side: Side, avg: Price) -> Result<(), FilterError>;
    // price_band: Option<PriceBand> = Binance PERCENT_PRICE_BY_SIDE (buy ∈ avg·[bid_down,
    // bid_up], sell ∈ avg·[ask_down, ask_up]); market-relative → not in check_order
    fn check_open_count(&self, open: usize, open_stops: usize, adding_stop: bool) -> Result<(), FilterError>;
    // max_open_orders / max_open_stops: Option<u32> = Binance MAX_NUM_ORDERS (stops
    // count too) / MAX_NUM_ALGO_ORDERS; counts = broker's book → brokers check at submit
}
```

`InstrumentId` = `venue:SYMBOL` (`binance:BTCUSDT`), case-normalized.
Configs may write bare symbols (`cli::symbols`): whitelist entries without
`venue:` take `exchange.venue` (backtest: `--venue`, console: the form);
in strategy params (not `script`) a string / list item / table key equal
(case-insensitive) to a whitelisted symbol becomes its full id; a bare
symbol on two venues of the universe is an error. Applied at config load,
in `backtest_report` and in the console's checks; downstream sees full
ids only.
Validated core types (`Instrument`, `Candle`, `Quote`, `Order`, `Fill`) built
only from `*Spec` via checking `new`/`try_from`; fields via `Deref`. Existing
value passed validation. `Fill.fee` is `Fee::{Base, Quote,
Other}` — Binance charges buy fee in base, sell in quote, or BNB; v1 position
accounting counts `Other { value: Some(v) }` like quote fee `v` (third-asset
fee valued in quote at fill time by venue broker), rejects `value: None`.
Positions average cost, fees included;
store total `cost_basis`, derive average (no accumulated rounding).
`AssetClass::Perpetual` (linear USDⓈ-M; notional = qty·price like spot;
`allows_short` true): `Position::apply` → `apply_perp`: signed qty, basis =
signed entry notional (no fees: avg_cost = entry price, long or short), fill
against the position closes first (realized = closed·(px − entry)·sign), rest
flips at fill px; fees (quote only, base refused) and funding
(`apply_funding(rate, mark)`: −qty·mark·rate, longs pay at rate > 0) →
realized. `MarketEvent::Funding { instrument, rate, mark, ts }`.
`AssetClass::Cfd` (eToro stock CFD, in progress: core only so far; plan +
probe findings in PROGRESS.md): `is_margined()` like Perpetual → same
`apply_perp` accounting (checked against the 2026-11-23 demo KO short);
`CorpAction::Dividend(Dividend { instrument, per_unit (gross, text), at (entitlement
cut = US close of the trading day before ex-date, like a split's) })`;
`Dividend::cash(qty, DividendTerms { long_paid, short_charged })` (∈ [0, 1]; GROSS =
1, 1) = qty·d·share, `Position::apply_dividend(&d, &terms)` → realized (long +, short −);
brokers on the event (`with_dividend_terms`, default GROSS): PaperBroker → position +
cash; PerpPaperBroker → position + wallet (eToro: "cash available"); engine refreshes ctx
position (as Funding); `Report::compute_with_dividends(.., terms)` books it like funding
(before the fills settled at the first close ≥ cut), `Report.dividends`;
`margin::close_out_price(pos, leverage, CFD_CLOSE_OUT = 0.5)` = entry·(1 ∓
ratio/leverage): eToro closes a position whose loss reaches 50% of ITS
margin, whatever the account holds (UK T&C 7.4–7.5). Fee 0.15%/side,
overnight 0 on easy-to-borrow shorts, `sellShort` + mandatory stop loss.
Paper: `PerpPaperBroker` + `PerpTerms::cfd(leverage)` (`close_out: Some(0.5)`,
isolated, one rate-0 bracket; a Cfd instrument refuses other terms; a 1x long =
the real share on eToro → never closed out, as live): close-out
checked on the trade bar, filled like a stop at market (close-out price, or the
open if gapped past), ordinary taker fee, whole loss to the wallet (gap past the
margin included), wallet floored at 0 (negative balance protection).
Backtest: `BacktestProvider::as_cfds(leverage)` (re-classes instruments
Cfd, `PerpSetup` with cfd terms, clearance 0, provider's fill model kept:
touch fills on eToro; asset classes [Cfd]); report treats `is_margined()`
like perps (cash by realized). Paper run: `[etoro] cfd = true` + `[paper]` → `Route::EtoroCfdPaper`
(`etoro::cfd_paper::EtoroCfdPaperProvider`: eToro feed via shared
`feed::market_feed`, `cfd_broker` = PerpPaperBroker 1x cfd terms +
TouchFillModel; books per Paper books (1p); live mode refused; demo
smoke 2026-12-07). CLI `backtest --venue etoro --cfd` (1x only:
leveraged CFDs pay overnight fees, unmodelled; note printed; dividends
replayed: see Dividends). Pinned: runner test 889.175. Measured: long_short_momentum on
8 large caps, daily, walk-forward 2022–2026 (k {1,2} × lookback {20,60,120} ×
rebalance {5,20}, capital 9000): with dividends picks −36.95%, median −6.88%; without
−8.64% / −6.11% (2026-12-17; first published +10.7% / −6.1%, grid not kept; pick swings
on near-tied train scores). 29 large caps
(no split 2022–26; CVX: no eToro bars), capital 6000 of 10000, fee 0.15%, 5 bps,
k {3,6} × lookback {20,60,120,240} × rebalance {5,21}, 365/90 d, 2023–Sep 2026:
picks +0.33%, median −11.41% with dividends (without +1.74% / −10.06%, reproduced)
vs SPY hold +93.4% (dividends, $9,000 of 10,000): no edge (step 4 built anyway, owner
2026-12-17). Account orders: `[etoro] cfd = true` + `cfd_fills = "venue"` →
`Route::EtoroCfd` (gated like `Etoro`; books `data/<network>-etoro-cfd.db`;
`EtoroConfig.cfd` re-classes instruments Cfd, asset classes [Cfd]). `EtoroBroker`
in a cfd run (any Cfd instrument): sell when flat/short → `sellShort` (settlementType
cfd, leverage 1, `mkt`, units, `stopLossRate` = 2·last close at 2 dp: eToro caps
to 1.5·entry, demo 2026-12-17); buy when short → close shorts oldest first
(`close_plan`, `.c<k>` legs); longs real. `check_cfd_order(held, order)` (shared by
`EtoroBroker` + `PerpPaperBroker` on Cfd: parity): short side market + base size
only, no order past flat either way. Reads: pnl `settlementTypeID` 0, leverage 1 =
ours in a cfd run (`isBuy` false → `EtoroPosition.short`, signed units in
`account_matches` / audit); lookup `asset.side` "short" → Sell fill; short close fill
= Buy, gross = 2·amount − units·rate (fee = gross − proceeds); history `isBuy`
false → outside close booked as Buy. Not booked in the account's books: dividends
(feed delivers them, broker ignores: PCAR probe pending). Demo smoke
2026-12-17 (sma_long_short 1m AAPL + restart + cover): books = account, audit clean.
`core::margin` (one-way USDⓈ-M): `Brackets` (contiguous from 0: floor/cap,
max_leverage, rate, cum; = `/fapi/v1/leverageBracket`), maintenance =
|notional|·rate − cum, `initial_margin` = notional/leverage,
`unrealized_pnl` = qty·mark − basis, `liquidation_price` = Binance FAQ
(WB − TMM₁ + UPNL₁ + cum − side·size·EP)/(size·MMR − side·size), bracket
chosen where the LP notional falls; isolated: WB = isolated wallet, others
0. Pinned by the FAQ's worked example (1,153.26 / 26,316.89).
`paper::PerpPaperBroker` (`PerpTerms { leverage, mode, brackets }` per
symbol, wallet in quote, assumed `clearance` fee rate): same FillModel /
slippage / fees (quote) as PaperBroker; fills move margin not cash
(isolated: opened·px/leverage wallet → position, closed share back,
realized + fees → wallet, funding → position margin; cross: shared
wallet; available, either mode = wallet + cross UPNL − cross IM − reservations:
an isolated symbol never takes what cross ones beside it need).
Refuses leverage above the bracket at the resulting size and an order
(available + what earlier-sent pending market reduce-only orders free:
`Pending.frees`, at submit and at fill, as live the close fills first; at submit an
order is judged on the position earlier pending market orders on its symbol leave:
marginal need, reduce-only clamped) whose exact wallet cost (`flow`: new margin − returned margin − realized −
fee; cross: ΔIM − realized) > available (submit at last close; fill at real price → dropped unfilled).
After each candle: low (long) / high (short) ≤/≥ liquidation price →
closed at LP (tick against trader) + clearance fee capped at margin left
there (isolated: its margin, cross: wallet), id `liq-N`; never loses past it.
A bar that breaches LP liquidates BEFORE any of its fills except one at an open
short of LP (path unknown → worse case; a stop past LP never fills first), and the
liquidation cancels the symbol's pending orders (Binance; CFD close-out keeps them).
Insurance only past the account's equity: cross floors the wallet at −(other cross
UPNL), CFD close-out at −Σ other positions' (margin + UPNL); what was absorbed →
`Broker::forgiven` (`Forgiven { at, instrument, amount }`) → `RunReport.forgiven` →
report adds it to cash right after that liq fill (`Report.forgiven`, line "loss absorbed").
Halts refuse new orders, a delisting cancels from `at` + refuses (spot parity).
Backtest: `BacktestProvider::with_perp(PerpSetup { terms, clearance })`
→ PerpPaperBroker (wallet = initial cash; asset classes = Perpetual only),
`with_events` merges `Funding` (engine: Funding → ctx position refreshed,
no fill). `Report::compute_full(.., events, ..)`: perp fills move cash by
realized only, funding booked before fills settled at the first close ≥ it
(broker order; Binance stamps funding ms after the hour), equity = cash + qty·close
− basis, closed trade = fill against the position; `Report.funding`.
Mark price: `MarketEvent::Mark(Candle)` (mark-price bar, before the trade bar
of the same close; strategies ignore it; ts = close). PerpPaperBroker checks
liquidation on the mark bar of the same open time if delivered, else the
trade bar. Backtest: `fetch-data` caches `/fapi/v1/markPriceKlines` under
`mark/<venue>/<SYM>-<iv>.jsonl` (`fetch_marks`), CLI replays them
(`mark_events`; none → warning). Paper: `usdm_paper::MarkWatch` fetches each
closed bar's mark bar over REST (published at once, checked 2026-11-18; miss
= warning, trade bar). Live: the venue liquidates itself.
Data (`exchange::binance::usdm`): venue `binance-usdm` (own ids, cache,
books); `PublicClient::usdm(host)` klines `/fapi/v1/klines`;
`perp_instrument` from `/fapi/v1/exchangeInfo` (PERPETUAL or
TRADIFI_PERPETUAL — stock/ETF/commodity perps SPYUSDT, AAPLUSDT, XAUUSDT:
24/7, funding 8 h, from 2026-04; demo fee 0.04% taker / 0 maker;
overnight-only SPY Apr–Dec 2026 +4.7% after taker + funding vs hold
+11.2%: no edge — + margin =
quote only; MIN_NOTIONAL `notional`, caps `limit`, no band: futures'
PERCENT_PRICE is vs mark) + `liquidationFee`; `funding_rates` (mark
`None` when venue left it empty: pre-2023 history); `brackets` (signed
`/fapi/v1/leverageBracket`, numbers read from text via
`SignedClient::signed_text`; demo key works on demo + testnet hosts).
Cache (`backtest::perp`): `funding/<venue>/<SYM>.jsonl`, `perp/<venue>/<SYM>.json`
(`PerpData { liquidation_fee, brackets: Option }`); `fetch_funding` head/tail
like klines; `funding_events`: missing mark → bar open containing it (or
last close after), none before → skipped, count noted. CLI: `Venue::
BinanceUsdm` (`binance-usdm`): `run` local paper or venue orders (`[perp] fills`);
`fetch-data` + funding, fee, brackets (`--brackets-from demo|testnet|live`,
key from env, failure keeps cached); `backtest --leverage N --margin
isolated|cross [--clearance r]` (default = max cached liquidationFee), fees
in quote, no brackets → refused, `--earn-ratio` refused. Checked
2026-11-17: 1x BTC Feb–Aug 2026 = hand recompute exactly (802.23049863).
Paper run (`binance::usdm_paper`): `UsdmPaperProvider` = `FundingWatch`(
`ReconnectingFeed`(ws `wss://fstream.binance.com/market/stream` — legacy
`/stream` upgrades but sends no klines, 2026-11-17 — + `/fapi/v1/klines`)) + `PerpPaperBroker`
(today's filters, clearance = config else max liquidationFee). `FundingWatch`
polls `fundingRate` after last seen (start = run start, nothing replayed)
every `FUNDING_POLL` (5 min), delivers before the next event stamped with
its ts; no mark → skipped + warn; failure = warning. Config `[perp]
{ leverage, margin, brackets_from (default demo), clearance }` + `[paper]`
required, no 1s, no URL overrides; brackets signed via env key at start;
books per Paper books (1p; default in memory: `[api]` over in-memory books
(`cli::paper_books`: `SqlStore::in_memory`, fed from `Snapshot.new_fills` +
changed positions by a background task; network shown `paper`; `/orders` empty)).
`[perp.symbols.<SYM>] { leverage, margin }` (bare or full id, whitelisted,
resolved at load: `PerpSection::margin_for`) = per-symbol terms for paper
(`PerpTerms`) and venue (`UsdmConfig.per_symbol`, `prepare` per symbol);
backtest CLI one `--leverage`/`--margin` for all.
Orders (`binance::usdm_live`, `[perp] fills = "venue"`; default "local" =
paper above): `UsdmProvider` on `exchange.network`'s futures host (live
fapi / demo-fapi / testnet.binancefuture.com; ws `/market` path on each;
testnet and demo = same book), gated like spot (`--paper` = testnet/demo,
real money = all three locks). Startup: `prepare` (one-way mode and single-asset margin required
(`/fapi/v1/multiAssetsMargin`, demo 2026-12-14), never switched; marginType, `-4046` ok; leverage, Binance's echo must
match), `reconcile` (journal rows: find, cancel, wait, record, close;
`tb…` orphans refused / `--cancel-orphans`; `align` over 7 days). `UsdmBroker`:
`POST /fapi/v1/order` MARKET/LIMIT; stops → `POST /fapi/v1/algoOrder`
(CONDITIONAL, triggerPrice, CONTRACT_PRICE; journal id = algoId; polled as
algo until `actualOrderId`, then as that order; reconcile + orphan scan check
algo orders first / `openAlgoOrders`; checked on demo 2026-11-18),
`Size::Quote` → base at last close (paper converts at fill: small diff);
settle polls every working order (`order` + `userTrades?orderId`); Funding
event → `/fapi/v1/income` FUNDING_FEE + SPECIAL_FUNDING_FEE (off-schedule, 2026-09; stored `special-<tranId>`; live host only: demo/testnet time out on it, `-1007`, 2026-12-15) since last read (first: 7 days back if
held, else run start) → `Ledger::record_funding` (table `funding`, migration
6, unique (instrument, tranId), folded into holding realized via
`Position::credit`); each Candle `align`:
`/fapi/v3/positionRisk` vs books, differ → `userTrades` since run start (7-day
windows up to now, venue max; ≤ 3 months back; full answer continued), trades
not from a working order of ours (an untriggered stop's `actualOrderId`, algo re-read,
stays ours) adopted (`venue-<orderId>`, warn:
liquidation/ADL/manual — bot needs its symbols to itself), still differ with
nothing working → run stops. BNB fee → error (turn off fee burn). Futures
rejections `-2019 -2027 -2028 -4164` = order rejections. Books: same schema
(signed holding), own db `data/<network>-usdm.db`; exit cancels orders,
positions stay open. Strategy state + `[api]` as spot (`cli::observe_run`, shared). Checked on demo 2026-11-17
(sma_long_short 1m, 2x isolated): short, flip, stop → books = Binance
(position 0.0031, 3 trades, realized −0.59727811), no orders left.
Cancel-after (`exchange::cancel_after`, `[exchange] cancel_after_secs`, `preflight::cancel_after`):
venue dead-man's switch. `Countdown { arm(timeout), disarm }`; `Heartbeat::start` arms once (refusal =
start refused), renews every timeout/3 from its own task while the broker's `beat` (each submit +
settle) is within `quiet_limit` = `ws::stale_after(interval)` + max_outage (longer quiet = engine stuck
→ left to run out); dropped with the broker; close-out disarms after reconcile (failure = warn;
close-out failed → left running). 10–120 s, ≥ 3 × http_timeout_secs, 0 = off; refused off OKX /
USDⓈ-M orders and on local paper. OKX (`okx::broker::OkxCountdown`, docs 2026-12-27): `POST
/api/v5/trade/cancel-all-after` {timeOut, tag = run tag} at TAG level (account level hits other bots /
manual orders; ≤ 20 live tag timers, 51071); regular orders sent with `tag`, stops (algo) without →
never cancelled; default max(60, 3 × http timeout); canned only. Binance USDⓈ-M
(`usdm_live::UsdmCountdown`): `POST /fapi/v1/countdownCancelAll` per symbol (ms, weight 10); CANCELS
ALGO ORDERS TOO (demo DOGEUSDT 2026-12-27: STOP_MARKET, reduce-only STOP_MARKET, TAKE_PROFIT_MARKET
cancelled with the LIMIT) → default off (owner keeps stops), on only when set; ignored test
`live_countdown`. Venue cancel = ordinary end (settle/reconcile: fills kept, row closed).
Spot positions non-negative owned inventory. Quantity sign = value
concern, not compile-time invariant — v2 signed (short/perp) position
must reuse type, not force rewrite. Don't encode `quantity ≥ 0` as
type-level law (no unsigned/`NonZero` qty, no `try_from` rejecting negatives).
Sign = runtime policy: `Instrument::allows_short()` (= `is_margined()`: Perpetual, Cfd),
checked by `Position::check_against(&Instrument)`; `from_parts` checks only
sign-agnostic consistency (basis sign = qty sign, flat ⇒ zero basis).

Strategy reacts to **MarketEvent**, not only candle, so loop
survives non-price events equities/options bring (session boundaries,
corporate actions, expiry). v1 emits `Candle` only; other variants exist so
later adding additive, not rewrite:

```rust
#[non_exhaustive]  // strategies keep fallback arm; engine matches all
enum MarketEvent { Candle(Candle), Quote(Quote),
                   SessionOpen { venue: VenueId, ts: Timestamp },   // carry ts: orderable
                   SessionClose { venue: VenueId, ts: Timestamp },
                   CorporateAction(CorpAction),
                   Delisting { instrument, at: Option<Timestamp>, ts },
                   TradingStatus { instrument, trading: bool, ts } /*, Expiry deferred */ }
// MarketSession { instrument, open, ts }: scheduled session close/open at a
// venue that queues orders while closed (eToro); ctx.closed(id); orders allowed
// (tradable unchanged), still ranked; multi-coin stops waiting once its bars stop.
// TradingStatus: venue halt/resume, no schedule (ctx.halted(id); ctx.tradable
// = !delisted && !halted). While halted: risk + PaperBroker refuse every order
// on it (resting kept), engine exit pauses, multi-coin strategies don't wait
// for it (completes), don't trade it (portfolio), don't pick it (rankings),
// ratio_hop holding it waits, grid idles. Live-only (backtest gaps → cut).
// Delisting: venue scheduled `instrument` to stop trading at `at` (None =
// schedule withdrawn); ctx.delisting(id) / ctx.delisted(id) (now ≥ at). From
// announcement risk refuses orders that could open/add (`exchange::exposure::opens_by`: buy unless
// it only covers a short; sell unless it only reduces a long, shortable class only: spot = no buys; an order past
// the position flips → opens; unknown size = opens; same rule for filing, depeg, daily-loss, stale, account_max); from at − EngineConfig.delist_exit
// (`[engine] delist_exit_hours`, default 24) engine::exit_delisting each event
// cancels working orders on it (once each), then once none working/cancelling
// closes the lot-rounded position at market, reduce-only (sell long, buy short; dust stays); engine-own orders: no
// on_order/on_rejected, refusals → RunReport. Same in backtest (parity).
// CorpAction::Split(Split { instrument, ratio (units after per unit before),
// at (venue's switch to the new scale) }): ts = at; Position::apply_split
// (qty × ratio, basis + realized kept); Split::adjust(candle, reference):
// closed before at → prices ÷ ratio, volume × ratio; straddling at → each
// price old-scale if past the geometric midpoint from reference (last
// new-scale close), rescaled, high/low widened (eToro NVDA 2024-06-07 bar:
// open 1192, close 120.6). Engine on a Split (after settle: brokers
// apply_split their position, paper last close / perp mark ÷ ratio):
// ctx position refreshed, every working order on it cancelled (engine-own,
// like the delisting exit), ctx history rescaled (`driver::apply_split`,
// bumps a rewrite count the script Mirror rebuilds on), then
// `Strategy::on_split(ctx, split)` (default on_event dispatches; default
// no-op): trailing_stop extreme ÷ ratio, ratio_hop baseline × ratio, grid
// stops (levels are params). Later Candle/Backfill opening before a seen
// split → `Split::adjust`ed before settle/history/strategy (one view).
// Scripts get no on_split (their `this` isn't rescaled).
// MarketEvent::ts(): candle → close_time (bar known), never open_time.
// Backfill(Candle): late bar (live: warm-up / reconnect gap; backtest: warm-up
// before --from) → engine adds to history, default on_event ignores (not a
// decision), paper broker doesn't settle on it. Only deliberate live/backtest
// difference: backtest has no outages.

trait Strategy: Send {
    fn name(&self) -> &str;
    fn on_start(&mut self, _ctx: &mut Context) {}
    // default: Candle → on_candle, other events ignored
    fn on_event(&mut self, ctx: &mut Context, e: &MarketEvent) -> Vec<Signal> { .. }
    fn on_candle(&mut self, _ctx: &mut Context, _c: &Candle) -> Vec<Signal> { vec![] }
    fn on_fill(&mut self, _ctx: &mut Context, _f: &Fill) {}  // signals via ctx.submit
    fn on_order(&mut self, _ctx: &mut Context, _o: &Order) {}  // accepted: learn its id
    fn on_rejected(&mut self, _ctx: &mut Context, _s: &Signal, _reason: &str) {}
    fn overlay(&self, _id: &InstrumentId, _bars: &[&Candle]) -> Vec<(&'static str, Decimal)> { vec![] }
    // chart lines the strategy decides by; display only, engine never calls; same window fns as
    // decisions (indicator::sma, donchian, …): sma_trend, sma_long_short, dual_ma_cross,
    // donchian_breakout, bollinger_reversion, atr_breakout, supertrend, ichimoku
    fn overlay_panes(&self) -> Vec<OscillatorPane> { vec![] }
    // lines on their own scale under the price (OscillatorPane { name, lines, histograms, levels });
    // `strategy::chart_lines(s, id, bars, range, history_len)` → ChartLine (each bar from ≤ history_len
    // bars up to it), shared by console + dashboard. Panes: rsi_reversion (rsi + levels; trend_period →
    // price `trend`), macd_cross (macd, signal, histogram), stochastic (k, d, levels); avwap price + band
    // both at routing, end of the emitting event: before any fill of it (an
    // order can fill before it's ever in open_orders); hook signals → next event
}
// Context: now, instrument(s) (universe = resolved whitelist), position,
// open_orders (ids for Signal::Cancel; as of last settle), cancelling_orders
// (cancelled, venue hasn't confirmed: may still fill; never cancel again),
// history (≤ history_len closed candles, oldest first, ends at current event),
// delisting(id), delisted(id), halted(id), tradable(id), params, submit,
// indicator(series) / indicator_history(series) (≤ history_len days, day
// order, revised day replaced). Engine mutates via `strategy::driver` (strategy calling it
// only corrupts own view; broker = source of truth).
// Indicator(IndicatorValue { series: SeriesId [a-z0-9_]{1,32}, day (UTC
// midnight), value: Decimal, known_at }): market-wide series (VIX, S&P 500,
// HY spread), ts = known_at; new() refuses known_at < day + 1 d. Brokers
// ignore it. `check_lookahead_with_events` doubles values known after the
// cut (0 → 1). Producer: backtest `--indicators k,..` (`macro_data::events`;
`fetch_missing` first: a series with nothing cached downloaded once, note
printed, cached ones never refreshed → reruns offline/repeatable;
// console field too; lookahead check gets them): raw cached values, known_at
// = day + 2 d 00:00 UTC (sources record no publication time; Cboe posts US
// evening, FRED next US morning → D+1 early; early = backtest trades unknown
// news, late = ≤ 1 d slower → err late; weekly stlfsi = day + 7 d: dated
// Friday, FRED posts Wed 9:00 CT / Thu in holiday weeks, calendar read
// 2026-12-14; `macro_data::known_at`, shared with live; `Indicator::launched`:
// stlfsi 2022-11-10, usd_broad 2019-02-04 (ALFRED first vintage, read 2026-12-20:
// earlier history computed later with hindsight) → known ≥ launch + 1 d, warning;
// `Indicator::revised` (stlfsi weekly re-estimate: 1,457/1,719 values moved in 5 d;
// usd_broad yearly weights; net_liquidity, stablecoins) → warning: cache = today's
// values, first releases not kept (unless `FRED_API_KEY`)), note per series.
// First releases: env `FRED_API_KEY` (`FredKey`: [a-z0-9]{32}, Debug hidden, URLs
// never in errors: reqwest `without_url`) → `fetch-macro` / `fetch_missing` also
// `fetch_first` (`api.stlouisfed.org/fred/series/observations` output_type=1 over
// `series/vintagedates` windows of 1,900 (FRED refuses > 2,000: RRPONTSYD 2,667;
// output_type=4 drops pre-archive days), earliest realtime_start per day, rescaled to
// today's units via `fred/series` periods: WTREGEN billions → millions 2025-11-13)
// for `Indicator::first_ids` (stlfsi, usd_broad, net_liquidity parts) →
// `data/macro/first/<key>.csv`; `events` replays it instead of the cache when present
// (known_at rule + launch unchanged), else warns with the hint. Key set → current FRED
// values via the API too (fredgraph.csv answered 403 on 2026-12-20). Measured first vs
// today (2026-12-20): stlfsi median 13.9% (2.2% since 2023), usd_broad 1.4% (0.2%),
// net_liquidity max $5 bn. `fetch-macro` skips a first-release file written < 24 h ago
// (`FIRST_FRESH`; full download ~30 s). Live unchanged. Live: config
// `[indicators] series, poll_minutes (60, ≥ 5), data_dir` → `cli::macro_live::
// WithIndicators` wraps every run's provider (feed only): poller downloads into
// the cache (failure = warning), whole cache queued before the first event; day D
// released just before the first event with ts ≥ known_at (tie → indicator first,
// as backtest merge), late/revised → before the next event stamped with the
// previous event's ts; per release only the newest history_len days per series;
// unchanged re-download dropped. Log: one info line per live batch,
each value (and warm-up releases) at debug. Parity test: same cache, backtest vs wrapper →
// same ctx view at every bar. `Snapshot.indicators` → `[api] dashboard` panel.
// Filing(Filing { instrument, form, items N.NN, accession, accepted_at, known_at ≥ accepted }; ts =
// known_at) + Depeg { asset, depegged, price, ts }: ctx.filings(id) (≤ 32), filed(id, item),
// depegged(asset), quote_depegged(id). Engine gates (`EngineConfig::filings: FilingGate { bankruptcy
// true, listing_notice false (3.01 also filed for voluntary exchange moves: WMT 2025-11-20),
// exit_on_bankruptcy false, window 365 d }`, `depeg: DepegGate { refuse true, exit false }`): a Submit
// that opens() refused while 1.03 (or 3.01 if on) known within window, or quote depegged; Reduce/sells
// pass; exits via close_instrument. Sources (cli): `filings` = SEC EDGAR submissions JSON (env
// SEC_USER_AGENT, never stored; ≤ 5 req/s; 8-K/8-K/A; known_at = acceptance (UTC) + 15 min; today's
// ticker→CIK map: delisted issuers unfindable); `depeg` = Bitstamp hourly usdtusd/usdcusd (USDT, USDC
// only), Rule { 0.02, 2 bars } (2021–26: trips only USDC 2023-03-11/12), ts = close + 10 min. Backtest
// `--filings SYM,.. [--filing-window-days] [--listing-gate] [--exit-on-bankruptcy] --depeg USDT,USDC
// [--depeg-threshold] [--depeg-bars] [--depeg-exit]`; live `[filings]` / `[depeg]` →
// `cli::guard_live::WithGuards` (release rule = WithIndicators; parity test). Depeg exit sells into the
// depegged coin (price exposure only). Exposure: `Broker::quote_cash(asset) -> Option<QuoteCash { held,
// spendable }>` (paper brokers; venue brokers None) → `Snapshot.quote_exposure` (/status, dashboard panel while
// depegged, `tradebot_quote_depegged`, `tradebot_quote_exposure` include_money) + `RunReport.depegs` →
// `Report.depegs`. `DepegGate.exit_to` (whitelisted stable pair in the run's quote, e.g. USDCUSDT): after the
// depeg exit closes the rest → engine-own market buy for quote_cash.spendable, once per depeg; refused when its
// base depegged or no cash. `[depeg] exit_to` (needs exit; local paper only: venue brokers can't size it),
// `--depeg-exit-to`, console "exit into"; parity test in guard_live. Scripts: Rhai `ctx.filings(id)` / `filed(id, item)` (ms or `()`) /
// `depegged(asset)` / `quote_depegged(id)`, Lua same via `ctx:` (`nil`); Filing fields `instrument form items
// accession accepted_at known_at`, `has_item(item)`; Context keeps them behind `Arc` (copy on write) → shared
// by the script `View`. Console backtest form: filings, filing_window_days, listing_gate, exit_on_bankruptcy,
// depeg, depeg_threshold, depeg_bars, depeg_exit → `GuardArgs` (shared with `backtest_report`); benchmark
// keeps only its symbol's filings; console lookahead replays guard events + gates.

#[async_trait] trait MarketData { async fn next(&mut self) -> Result<Option<MarketEvent>>; } // feed error stops run
#[async_trait] trait Broker {
    async fn submit(&mut self, o: Order) -> Result<OrderId>;
    async fn cancel(&mut self, id: OrderId) -> Result<()>;
    async fn settle(&mut self, e: &MarketEvent) -> Result<Vec<Fill>>; // pending vs NEW event; live: drain venue fills
    fn position(&self, i: &InstrumentId) -> Position;
    fn open_orders(&self) -> Vec<Order>;  // snapshot → ctx after each settle
    fn cancelling_orders(&self) -> Vec<Order> { vec![] } // cancelled, may still fill → ctx
                                          // (Binance: until closed + all trades in)
    fn paper_account(&self) -> Option<PaperAccount> { None } // local paper: durable state
    fn restore_paper_account(&mut self, a: PaperAccount) -> Result<()>; // default refused
}
```

**Fills are a swappable `FillModel` inside the broker (LEAN-style).** PaperBroker
holds `FillModel` + `SlippageModel` + `FeeModel` as trait objects; default
`NextOpenFillModel` implements fill-model section rules. Backtest and
live differ only by plugged fill model — live's "model" = real
exchange. `VolumeFillModel<M>` wraps any model: fill only on a bar
where size ≤ share·volume (base; quote budget vs quote_volume), all or
nothing: else market/GTC wait (fills there per inner: market at that
open), stop-market → `Trigger` then fills at the first open with
volume, IOC/FOK expire; no impact cost. CLI `backtest
--max-volume-share r` (0 < r ≤ 1; eToro refused: no volume);
`BacktestProvider::with_max_volume_share`. Measured share of bars where
$1k > 10%: MAX BTCUSDT 1h 20%, SPYUSDT perp 15m 8%, Binance spot ≥ 1h 0%;
sma_trend MAX 1h 2024–Nov 2026 $1k: 2922.65 capped vs 2902.44.
Engine and strategy never see this.

Engine generic over `Provider`. Backtest = `BacktestProvider`
(kline replay + PaperBroker). Live = `BinanceSpotProvider` (ws + BinanceBroker).
One loop, one strategy, provider swapped — that identity = whole correctness
story. Backtest must replay same `MarketEvent` stream live produces, so parity
holds for every event type, not just candles.

Loop order matters: each event, broker settles pending orders against
NEW event *before* strategy runs, so order decided at t fills
at t+1. Prevents deciding on close and trading at it.
`engine::run` per event: (1) feed ts must not go backwards → else stop;
(2) `broker.settle(event)`; (3) each fill → ctx position from broker →
`on_fill`, *before* event joins history (fill at open must not see that
close); (4) event → history → `on_event`; (5) signals → `engine::risk` →
broker, `created_at` = event ts → `on_order` / `on_rejected`; (6) delisting exit;
(7) kill switch (`EngineConfig::kill_switch: Option<KillSwitch { capital,
max_drawdown }>`, `[engine] kill_drawdown` + `kill_capital`, backtest
`--kill-drawdown` with capital = initial cash): at each Candle, equity =
capital + Σ whitelist (realized + `Instrument::notional`(qty, last close) −
basis); peak from capital; equity ≤ peak·(1 − dd) → tripped: strategy muted
(no hooks), every instrument closed like the delisting exit
(`close_instrument`, shared), once all flat/dust and idle → loop ends (that event still observed: snapshot + state),
`RunReport.killed` / `Report.killed` (printed); metric
`tradebot_kill_switch_total`, alert `KillSwitchTripped`. `run`: trip →
`KillSwitchTripped` error (exit non-zero) + marker
`data/kill-switch/<venue>-<network>-<name or strategy>.txt` (config `name`); marker present →
start refused unless `--clear-kill-switch` (supervisor can't resume).
`EngineConfig { .. }` literals end `..Default::default()` (new fields break no caller) unless every field is
listed (cli run routes: clippy `needless_update`).
`[limits] max_exposure` (`EngineConfig::max_exposure: Option<Notional>`, backtest `--max-exposure`):
`engine::risk::check_exposure` after `to_order`, non-reduce-only Submits: bot exposure
(`exchange::exposure`: Σ whitelist |notional(qty, last close)| (no close → |basis|) + what each
working/cancelling order could add, counted whole; order at last close else own price, quote-budget
buy = budget, perps by |notional|, flip = growth of |qty|; unvaluable → budget full) + order's
addition ≤ limit (exactly at = allowed); adds nothing (sale, cover, reduce-only) → passes; refused
not clipped (`RiskRejection::OverExposure`, metric code `exposure`). Same in backtest. Orders accepted earlier
on the same event count too (`Run::routed`: ctx working orders are as of settle). `[limits.groups.<name>] { symbols,
max_exposure }` (`EngineConfig::exposure_groups`; names [a-z0-9_]{1,32}; symbols via `symbols::listed`; backtest
`--group name=SYM,SYM:amount` repeatable, replay copies, benchmark clears): after `check_exposure`, each group holding
the instrument (name order, first refusing named): Σ group (same valuation, gross) + routed + order's addition ≤
cap, else `RiskRejection::OverGroupExposure { group }` (code `group_exposure`, no group label). Same in backtest.
`[engine] daily_loss` (`EngineConfig::daily_loss: Option<DailyLoss { limit: Notional, flatten }>`, backtest
`--daily-loss` [`--daily-loss-flatten`]): quote amount (P&L difference → no capital). P&L as the kill switch
(`Run::pnl`) at each Candle BEFORE `on_event`; baseline = P&L at the last candle before the UTC day began (first
candle: its own); P&L ≤ baseline − limit → Submits that `opens` refused until the next UTC day
(`RiskRejection::DailyLoss`, code `daily_loss`; reductions pass, working orders kept; not a stop); `flatten` =
`close_instrument` all, once per tripped day (not when killed). Metric `tradebot_daily_loss_total`, alert
`DailyLossLimitHit`. `DayMark { day, baseline, tripped }` in `Snapshot.daily_loss` → books' `strategy_state` row
`engine:daily_loss` (`day-mark-v1`) → `EngineConfig::daily_resume`, same UTC day only. Replay doesn't model it.
`[engine] stale_after_bars` (`Option<u32>` ≥ 1, backtest `--stale-after-bars`): Submit that `opens` on an
instrument whose newest close is > N × its interval before the event ts refused (`risk::is_stale`; no bar =
stale; `RiskRejection::Stale`, code `stale`); event time, never the clock (parity). Catches decisions on another
instrument whose bars stopped or on non-bar events; closed market (eToro weekend) counts as stale once N old.
`[limits] account_max` (`exchange::account_cap::AccountCap`): order routes only
(`Route::checks_account_max`; local paper refused at preflight); broker `submit`, orders that
`exposure::opens`: account holdings + every open order on the account (anyone's: what it could add,
`exposure` rules, stops whole, reduce-only 0; Binance spot `/api/v3/openOrders` no symbol, weight 80;
USDⓈ-M `openOrders` + `openAlgoOrders` (weight 40 assumed); OKX `orders-pending` + algo, ≤ 10 pages; eToro
pnl `orders` + `ordersForOpen`) + own working + other bots' reservations + order ≤ cap, else
`Rejected(OVER_CAP)`; foreign margined orders per instrument together: max(|held + Σbuys|, |held + Σsells|) − |held|;
OKX foreign market buy without `tgtCcy` = quote budget; own orders and reservations the read already shows
skipped by client / venue id
(`AccountCap::placed`). Read at each check when older than `ACCOUNT_CAP_MAX_AGE` 5 s. Fail closed
(`READ_FAILED`, FailureStreak); whitelisted coin without a close → refused (`NO_PRICE`); unpriceable
asset → 0 + warn once; one quote across the whitelist (else `ExchangeError::Config`). Reservations shared
per account (sha256 of key values + network + venue: `books_lock::account_share_key`, no key stored) via
`account_share::ReservationStore`: `FileStore` = `data/locks/account-<hash>/` (this machine: `guard.lock`,
`<owner>.json`, liveness = OS lock on `<owner>.live`); `[limits] share_url` = `share_redis::RedisStore`
(any machine; `rediss://`, plain `redis://` loopback only, password from env `share_password_env`
(default `TRADEBOT_SHARE_PASSWORD`), required off loopback, never in URL): `SET NX PX` lease (10 s, wait
≤ 3 s) → others read, sum in Decimal in Rust (Lua doubles not trusted with money) → one fenced script
writes only under our token; heartbeat key 15 s / renewed 5 s; Redis `TIME` clock. Counting: a reservation
counts while working, after its end until an account read SENT ≥ `SETTLE_MARGIN` 2 s later (assumed, not
measured); dead owner's working entries → ended; pruned `PRUNE_AFTER` 10 min. Unreachable, 2 s timeout, lock
busy, lease lost, unreadable live file → `SHARE_FAILED` (fail closed). Live test (ignored `live_two_owners_share_reservations`,
`TRADEBOT_TEST_REDIS_URL`) passed 2026-12-29 on Redis 8.12.2, loopback, no TLS / password (both untested). Without Redis, bots on different
machines can overshoot by ≤ one order each within one read; sub-accounts funded with their share strongest.
`Signal::Reduce { instrument, side, qty, kind }` = reduce-only (venue
`reduceOnly`): risk as Submit + `Order::with_reduce_only` (base size only;
`Order.reduce_only()`, serde field only when true), never refused as opening
on a delisting; every broker `check_reduce_only` (qty ≤ the position it
faces, else refused; spot: buys refused), perp paper clips the fill to
what's left (never opens/flips), live sends `reduceOnly=true`; Rhai
`market_reduce(id, side, qty)`.
`Signal::AdjustMargin { instrument, delta: Notional }` (+ in, − out of an
isolated perp position's margin; Binance `positionMargin`): no order, no
risk sizing; engine refuses outside the whitelist, else
`Broker::adjust_margin` (default refused: spot, eToro, CFD, cross) applied
at once, refusal → `on_rejected` + RunReport like an order's. Paper
(`PerpPaperBroker`): wallet ↔ isolated margin, LP follows; needs a
position; add ≤ available; removal leaves margin + UPNL ≥
|qty|·mark/leverage and margin ≥ 0 (Binance publishes none; demo 2026-12-17:
profit counts; unrealized profit never withdrawn past the margin).
Live `UsdmBroker`: `POST /fapi/v1/positionMargin` (amount = |delta|, type
1 add / 2 reduce; `margin::transfer_amount`: 8 dp toward zero, paper too), flat/zero refused locally, `-4049 -4050 -4051 -4054
-4055` = rejections (demo 2026-12-17: codes, reply, LP moved), nothing booked (books hold no margin; align/audit
compare qty only). Report unaffected (margin moves, equity doesn't). Rhai/Lua
`adjust_margin(id, delta)`.
`Signal::Transfer { from: VenueId, to: VenueId, amount }` (> 0): quote between two
venues' wallets, no order, at once; engine refuses same venue / venue outside the
whitelist, else `Broker::transfer` (default refused: no live broker transfers);
`SplitBroker` (hedge) = spot `PaperBroker::withdraw` (≤ spendable: balance − earn −
reservations) → `PerpPaperBroker::deposit`, or perp `withdraw` (≤ available − positive
cross UPNL; isolated margins untouched) → spot `deposit`. Report unaffected (one cash).
Scripts can't emit it (getters only). Backtest caution: adding margin defers
liquidation by risking more wallet (a larger loss, later).
Risk v1: whitelist, only reducing orders on a delisting instrument, sizing (quote → base
at order price, except market buy keeps quote budget; market reference =
last close rounded to tick against trader, buy up / sell down: market order
sends no price, history under today's filters can be off tick), lot/tick
rounding (never more aggressive), `check_order`, then limit price
(limit, stop-limit) vs `price_band` around `average_price(history, now)`
(Binance `-1013 PERCENT_PRICE_BY_SIDE` caught before submit, same in
backtest; no band / no avg → unchecked). Strategy state: `save_state() -> Option<Value>` (versioned, money as strings)
in `Snapshot.strategy_state` after each event; `run_observed(.., resume)`
calls `restore_state(state, &ctx)` after `on_start`, all-or-nothing, must
refuse state contradicting books; refused → fresh + warning.
`Broker::take_recovered_fills` (startup reconcile) → engine takes and delivers to
`on_fill` with first non-Backfill event (history warm), before its settle.
`Broker::fills_mark` (newest books trade id whose fill reached the engine) →
`Snapshot.fills_mark`, saved with the state (`strategy_state.fills_mark`,
migration 7); live runs wrap the provider in `exchange::fills_mark::
WithFillsMark`: resumed with a mark → recovered = every trade of the
whitelist stored after it (exit close-out, errored settle, reconcile),
else the reconcile's list; mark held until they're taken.
`run_observed(.., &mut dyn Observer)` = same loop + `Snapshot` (positions,
open orders, last candles, newest indicator per series, counts) after each event; `run` = no observer, no
snapshot cost. Observer can't change run, must return fast. Rejected signal (risk, or venue refusing that one order:
`ExchangeError::is_order_rejection`) → `RunReport`, not fatal; other broker
errors (auth `-2015`, transport, clock, rate limit) stop run. `Strategy::fault() -> Option<String>`
(default `None`; script runtime error / budget) checked after each hook, before routing →
`EngineError::StrategyFault`, nothing it queued routed. Order ids deterministic (`o-1`, `o-2`, …).

## Strategy import — the Rust-specific problem
Python imports `.py` at runtime; Rust compiled, so "drop in strategy" has
four real answers. v1 registry; rest open via invariant 5.

| Approach | Recompile host? | User needs | Perf | Sandboxed | Use when |
|---|---|---|---|---|---|
| **Registry** (`inventory`) | yes | Rust + source tree | native | n/a | v1; strategies by you/contributors |
| **cdylib** (`libloading`) | no | Rust, exact compiler ver. | native | no (ABI/UB) | rarely |
| **Rhai script** | no | just write a script | interpreted | yes | external users, candle freq. |
| **Lua script** (`mlua`) | no | just write a script | interpreted | yes | external users who know Lua |
| **WASM** (`wasmtime`) | no | compile to wasm | near-native | yes | external users, sandbox + speed |

Built: **Rhai** (`strategy::script`, feature `rhai`, off by default):
`strategy.name = "rhai"`, `params.script` = path (cwd-relative), other params
= script's own (TOML float refused). Rhai `no_float` + `decimal`: every
non-integer number = `Decimal` (invariant 1); `sync`, `no_time`; no eval /
import (dummy resolver) / file / net; `MAX_OPERATIONS` 1M per hook call, call
depth 64, size caps; `print` → log. Hooks optional, named like trait's
(`on_start/on_candle/on_fill/on_order/on_rejected(ctx, ..)` → `()` | signal |
array), `check_params(params)` at build (throw = refuse), `restore(saved,
ctx)` → `()` take | string refuse (no `restore` → always fresh). `this` = one
state map, encoded to JSON after every hook (decimal = `{"$decimal": s}`;
unsavable value = fault in backtest too), saved in envelope with script
SHA-256 (edited script → fresh). `ctx` = Arc snapshot of `Context` per hook;
candles shared via an `Arc` mirror synced incrementally (rebuilt if ends
disagree); `ctx.history(id, n)` = newest n (whole history costs O(history_len)
per call). Release, 265k 1m bars: native 2.9 s, script 11.8 s (~35 µs/bar).
Any script error → `Strategy::fault` → run stops. Shared boundary in
`script/mod.rs` (source, params split, envelope, `View` snapshot, `Mirror`
candle mirror, side/kind/tif names) for Lua and WASM later.
Built: **Lua** (`strategy::script::lua`, feature `lua`, off by default; mlua
`lua54 vendored send`): `strategy.name = "lua"`, same API, Lua idiom (methods
`ctx:history(id, n)`, fields `.`, lists from 1, global `state` table instead of
`this`, `error()` = throw). Money = `Dec` userdata (`dec("0.001")`/
`parse_decimal`, exact metamethods incl. mixed int, checked arithmetic →
error on overflow / ÷0); float literal → build refused (`float_literal`
lexer: strings/comments skipped), float `math` fns removed, runtime float
(int `/` int) → fault where it meets money/decimal/state. Sandbox: TABLE,
STRING (no dump), UTF8, MATH (no random/float fns); no load/dofile/require/
collectgarbage/raw*/metatable fns; `MAX_INSTRUCTIONS` 10M per hook (hook
every 1000), `MEMORY_LIMIT` 64 MiB; globals frozen after the chunk runs.
`strategies/sma_trend.lua` = built-in fills (`backtest/tests/lua_script.rs`)
+ restart case. Release 265k 1m BTC bars (2026-12-07): native 2.5 s, Rhai
17.0 s, Lua 24.2 s, no-op Lua 6.3 s; identical reports. Console: Rhai only
(`lua` excluded from its built-ins). `make check` FEATURES include lua;
release binaries + container `--features rhai,lua`.
`ctx.indicator(series)` / `ctx.indicator_history(series, n)` → Indicator
`series day value known_at` (Arc-shared, no copy per hook); example
`strategies/regime_trend.rhai` (sma_trend band 0 gated: VIX ≤ vix_max and
S&P ≥ mean of sp500_days values, optional vix_term_max: vix ≤ vix3m·max;
missing / older than max_age_days = risk-off → no buys, sell): tests =
sma_trend fills while calm, none without data, out while risk-off/stale,
term gate shut on inverted / missing vix3m, lookahead with events. Term
gate (`rhai-regime_trend-term`, 1.0) same window: +23.6% (dd 20.3%) vs
+27.2%: no edge. 2026-12-15 (macro README): eToro SPY/QQQ 2019–26 term gate
trails trend and hold; hold-unless-VIX/VIX3M>1.1 = 2 episodes, Nasdaq
2009–17 all thresholds trail hold. Crypto F&G on BTC 4h 2018–26: contrarian
< hold always; momentum reading ≈ trend rule (index built from momentum),
walk-forward picks +221.6% vs sma_trend +276.4%: no edge either. Examples
`config/examples/macro/params/` (`venue_examples_load` covers them: script
path from repo root, rhai skipped without feature), `make macro-data` /
`macro-backtest`. Measured 2026-12-07 BTC 4h 2018–Dec 2026, 1000/entry of
3000, fee 0.1%, 5 bps: gated +27.2% (dd 20.1%) vs sma_trend +49.1% (24.7%)
vs hold +114.3% (55.3%): no edge. Walk-forward (365/90 d, Sharpe, 32
windows) sma {20,50,100} × vix_max {20,25,30} × sp500_days {50,200}: picks
+83.0%, median +27.3% vs sma_trend sma {20,50,100}: +109.9%, +63.8%. Binance 4h bar 2017-09-06 16:00 has
close = open time → fetch-data refuses it (fetch from 2017-09-07).
Reference port `strategies/sma_trend.rhai` = built-in's fills exactly
(`backtest/tests/rhai_script.rs`, 2000-bar walk, 3 param sets) + restart
case. `make check` runs `FEATURES` (`rhai` + `lua` on strategy, backtest, cli);
`cli` feature `rhai` on in release binaries + container (no-recompile users).
v1: `inventory` so strategy file self-registers (`inventory::submit!`); add
one = add file — no central match — runs in backtest free.
`strategy.params` generic table each strategy deserializes into own typed
struct via serde (same compiled and later scripted). Rhai =
later "drop script" path; WASM = serious sandboxed/polyglot upgrade. cdylib
only if native speed AND binary distribution both needed (Rust no stable
ABI — compiler mismatch UB).

## Requirements → where they live
1. **Binance testnet + demo + live** — `BinanceSpotProvider` in `exchange::binance`.
   One client; base URL, keys from config (`exchange.network`:
   `testnet` default = `testnet.binance.vision`; `demo` = Demo Trading,
   `demo-api.binance.com` / `demo-stream.binance.com`, fake money, keys from
   demo.binance.com; `live`). Keys not interchangeable across networks. Same signing, same code path. More venues =
   new `Provider` impls, nothing else changes.
   Built: `BinanceSpotProvider` = `KlineStream` (combined ws streams; only
   `"x": true` closed bars emitted; dropped/stalled socket → `feed::ReconnectingFeed` reconnects (backoff
   1s→60s, ≤ `exchange.max_outage_secs` 600, then error stops run), subscribe
   then backfill gap over REST (all but newest per coin = `Backfill`, newest =
   `Candle`), dedup by last close time; refused pairs (OKX, Bybit: pair
   dropped mid-run): stream emits `TradingStatus { trading: false }` → `ReconnectingFeed` warns once,
   stamps it ≥ newest close delivered (none yet → next bar's time), skips it in REST backfill,
   resubscribes it on every reconnect (never on a healthy connection), its first live bar again
   preceded by `trading: true` (missed bars not fetched); `StatusWatch` folds feed halts with its
   polls (halted while either says so); backfill cut at oldest coin's newest
   bar (coins fetched in turn; later extra bar would run time backwards),
   rest left to stream (warm-up fetches 60 extra); REST bars judged closed by Binance
   server time (`/time`), MAX by local clock ±2 s; bars inside the settle margin
   re-read, never dropped; gap backfill keeps max(1000, history_len) newest per coin,
   more → oldest skipped, one warning with the count; first connect warms up `history_len`
   bars as `Backfill`; no closed candle within
   `ws::stale_after` = 2×interval + 60s → `Feed` "stalled" error, so half-open
   socket can't leave bot running blind; plus `ws::SILENT_AFTER` = 90 s with no
   frame at all (Binance pushes the forming bar every 2 s; MAX answers the
   30 s pings) → "silent" error, whatever the interval: a laptop that slept
   or changed networks reconnects within minutes, not 2 bars of awake time)
   + `BinanceBroker` (signed REST via `SignedClient`; key checked at startup
by signed `GET /api/v3/account` + `canTrade`, bad key = error before first candle; `Transport`/`Clock`
   traits for no-network tests). Orders carry run tag + our `OrderId`
   as `newClientOrderId` (`tb<start-ms base36>-o-N`: unique across runs);
   status/cancel by Binance `orderId` from submit ack, never client id; quote budget → `quoteOrderQty` (rounded toward zero,
   8 dp). `settle` polls open/cancelling orders' status + `myTrades`
   (`broker::order_trades`, shared with reconcile + USDⓈ-M: a full 1000 answer →
   re-read from `fromId` 0 with `orderId`, page by page, ≤ 50 pages; futures
   ignore `fromId` beside `orderId` (demo 2026-12-14) → `/fapi/v1/order` times,
   symbol trades from `startTime` = creation then `fromId` alone, own kept, until
   past `updateTime`);
   order dropped only when terminal AND trades sum to `executedQty`.
   Which: `binance::user_stream` (WebSocket API
   `userDataStream.subscribe.signature`, HMAC ok; listenKey = HTTP 410)
   names orders with an `executionReport` = hint only, fills still REST.
   Polled: named, submitted/cancelled since last settle, trades lagged
   status last poll; ALL before first subscribe, after reconnect, while
   down, after unreadable message, every `FULL_POLL_EVERY` (60s). Never
   connects → all every event (old behaviour); failure = warning, retry
   1s→300s, 60s silence = dead. No listenKey/keepalive: subscription
   lives with connection; Binance cuts at 24h + sends `serverShutdown` →
   renewed at 23h (`Timing::max_age`) or on that event, no backoff. `exchange.user_stream` (default true);
   off while `rest_url` overridden (would watch real host).
   Books (`exchange::Books` = `Ledger + OrderJournal + HoldingRepository`,
   `SqlStore`): order journaled before submit, fills recorded by Binance trade
   id, position = stored holding → survives restart (engine seeds ctx
   positions from broker before `on_start`). Balances outside bot's own fills
   ignored. `run` db: `db.url`, default `sqlite://data/<network>[-<name>].db` (`preflight::Route::books_url`; config `name` = several bots, one machine), migrated
   on open, network-stamped. One run per books (`cli::books_lock`): OS file
   lock `<sqlite file>.lock` (other backends `data/locks/<sha256(url)>.lock`,
   no password on disk), taken before open, held all run, freed by the OS
   on any exit (no stale lock); holder's pid + start shown to a second run,
   which refuses. This machine only (MySQL across machines: not covered).
   One bot per (account, network, instrument) too (`books_lock::acquire_instruments`,
   order routes only, local paper none): `data/locks/instrument-<sha256(key values,
   network, id)>.lock` held all run, so two bots with own books (`name`) on one
   symbol of one account are refused; sub-accounts (other keys) allowed.
   Refusals identical to PaperBroker. Fee in third asset (BNB; a whitelisted base asset → error: turn off fee burn) → valued
   (`binance::fees`) at `close` of 1m `{asset}{quote}` kline containing trade
   (REST includes minute in progress: valued during it = latest price then,
   after = final close), via that pair's `Instrument::notional`; approximation (myTrades omits
   Binance's rate). Minute not yet published (REST lags ~5 s on demo) →
   retried every 2 s, ≤ 30 asks; no such pair/candle → error, never guess.
   Reconcile (`binance::reconcile`, Binance = truth, books = which are ours):
   startup (in `provider.broker()`) and every exit incl. error and signal
   (`close_out`). SIGINT/SIGTERM/SIGHUP all = stop + close out (`cli::shutdown`);
   supervisor: `trade-bot service install|remove|status` (`cli::service`;
   templates `deploy/service/trade-bot.{service,plist}`, embedded; `service status` = parsed state (`service::query`); user-level
   systemd unit / launchd agent; keys only via `--env-file`, refused unless
   mode 600; live config only with `--live --i-understand` typed at
   install; restart on failure only; exit code 3 = `NEEDS_A_PERSON` (kill
   switch tripped / marker set): systemd `RestartPreventExitStatus=3`,
   launchd retries per minute, refused);
   second signal abandons close-out (process never held hostage), next start
   reconciles. kill -9/crash: only next start; run under supervisor
   (`Restart=always`) so orders aren't unwatched long. Each unfinished journal order: find (venue id, else client
   id; `-2013` on pending at startup = never placed; at exit left pending (a timed-out
   submit may still land); USDⓈ-M: `-2013` on a journaled id → tried as algoId before closing), cancel if working (strategy state
   not persisted → leftover order has no owner), wait until terminal + trades
   = `executedQty`, record trades idempotently, close. Startup-recovered fills
   (`Reconciled.fills`) → `BinanceBroker::with_recovered` →
   `take_recovered_fills` → strategy `on_fill`. Startup also refuses
   open `tb…` order not in books (bot under other db: fills untracked;
   `Orphans::Refuse` default, `run --cancel-orphans` = `Orphans::Cancel`:
   cancel them + start, never adopted (partial history), their fills stay
   outside books; venue can't tell lost db from second live instance) and
   books summed per base asset > account free+locked; whitelist where one asset is
   both a traded base and another pair's quote (BTCUSDT + ETHBTC) refused at startup; same rule during the run
   (`BinanceBroker::with_account_check`, on in the provider): candle, nothing
   working, no fill this settle, ≤ every `ACCOUNT_CHECK_EVERY` 60 s →
   `/api/v3/account` (weight 20), more in books → run stops. Others' open orders (manual, other
   software) only warned: books count own fills only; worst case bot order
   gets `-2010` (non-fatal rejection).
   Fault matrix (`doc/fault-matrix.md`, 2026-12-29): crash before submit, timeout after accept, duplicate
   fill, partial fill + restart, cancel/fill race, DB failure after a venue fill, stream loss, orphan `tb…` ×
   Binance spot / USDⓈ-M / OKX / eToro / paper books, each cell = tests or n/a + reason; DB failure via
   `test_db::FailingBooks` → run stops, next start's reconcile books the fill → `on_fill`. New broker /
   reconcile rule → add its cases to the page.
   `run --paper` = testnet or demo only; `run --live` needs `mode = "live"` +
   `exchange.network = "live"` + `--i-understand` (`cli::gate`, all combos
   tested); fake-money run refuses `*.binance.com` URL overrides except the
   two demo hosts.
   Pair status (`binance::status`): every network; `StatusWatch` wraps the
   feed (inside `DelistWatch`), polls `exchangeInfo?symbols=[..]` (weight 20)
   before first event + every `STATUS_POLL` (60 s); status ≠ `TRADING` (HALT,
   BREAK, ..) → `TradingStatus { trading: false }`, back → `true`; changes
   only, stamped like delistings; `-1121` (unknown symbol, e.g. delisted
   since) → per-symbol asks, unknown = not trading (public client reports
   venue errors as `Http` with body: feed keeps retrying 429). Checked on
   demo 2026-11-17 (`live_trading_status`, ignored test).
   Simple Earn (`binance::earn`, config `[earn]`: enabled=false, ratio, band
   "0.01", product flexible|locked + locked_days, interval_minutes 60; live
   network + Binance only, validated): `EarnSweep` from `BinanceBroker::settle`
   when due and no buy of ours working; reads `/api/v3/account` free quote +
   flexible (and locked) positions fresh each sweep (5xx = unknown outcome →
   seen next time, never retried); `plan`: fund = spot free + earn, move to
   ratio·fund if off by > band·fund (subscribe ≥ product min, ≤ spot; redeem
   flexible only; 8 dp truncated). Locked: top up only, `redeemTo` SPOT, no
   auto-renew. Ratio counts the account's whole quote cash. Amounts at debug
   log only. Docs read 2026-11-17 (list/position weight 150, sub/redeem 1);
   demo/testnet 404; not yet run live.
   Delisting schedule (`binance::delist`): live network on Binance's own host
   only (demo/testnet 404, checked 2026-11-17) → `DelistWatch` wraps the feed,
   polls `GET /sapi/v1/spot/delist-schedule` (`SignedClient::keyed`: key, no
   signature; weight 100 per docs) before first event + every `DELIST_POLL`
   (1h); whitelisted coin newly scheduled / moved → `Delisting { at }`, off
   the list before its time → `at: None`; stamped with next market event's
   ts (never wall clock: backfill after reconnect is older); poll failure =
   warning. Not yet exercised against the live host (no live key here).
   Rate limits (`exchange::rate_limit`, `binance::limits`): sliding-window
   log, not bucket (Binance windows fixed; full bucket = ~2× limit across a
   reset). Budget 80% of weight 6000/min, orders 100/10s, 200k/day; one
   limiter per provider shared by all its clients (weight per IP). Weights
   measured 2026-10-23 via `X-MBX-USED-WEIGHT-1M`; unknown endpoint = 20; futures new
   order / algoOrder count against ORDERS; fapi exchangeInfo, leverageBracket,
   positionMargin weight 1, income 30.
   Limits replaced by `exchangeInfo` `rateLimits` on every instrument lookup
   (`limits::apply_published`, no extra weight); defaults = fallback.
   Venue's higher usage header wins; 429/418 → hold all requests for
   `Retry-After` (default 60s), error still stops run. Request too big for
   budget → `RateLimited` (fatal).
   Shared (`[exchange] rate_limit_share` + `rate_scope` [a-z0-9._-]{1,64}; needs `[limits] share_url`):
   Binance spot/US/USDⓈ-M order routes (weight per scope + host, orders per sha256(key)), eToro per pool
   (sha256(keys)); local paper + other venues not. Local log admits first (venue headers still raise it), then
   `share_redis::RedisWindows` (Lua `RATE_ACQUIRE` on Redis TIME: trim, sum costs, wait or ZADD); `block_for` holds
   the whole scope. Store error / 3 s timeout → local only for 30 s, warn once (bans, not money: exits go on);
   unreachable at start → run refused. Live test `live_rate_limits_are_shared` passed 2026-12-30 (Redis 8.12.2).
   Every REST request bounded by `exchange.http_timeout_secs` (default 10,
   ≥ 1; `DEFAULT_HTTP_TIMEOUT` for clients built without config): stalled
   Binance → `Http` error → run stops, reconcile finds what a timed-out
   submit placed.
1b. **MAX (MaiCoin) spot** — `exchange::max`. NO testnet/sandbox: one
   production host, real balances → fake-money MAX = live MAX data + local
   PaperBroker, never orders. Built: `MaxPublicClient` (keyless):
   `/api/v3/markets` → `Instrument` (`max:BTCUSDT` = market `btcusdt`).
   Precision per MARKET not coin (BTC 8 dp on btctwd, 6 on btcusdt): lot =
   10^-`base_unit_precision`, tick = 10^-`quote_unit_precision`, may be
   negative (-3 → 1000) → `max::public::step`. Minimums + kline prices are
   bare JSON numbers → read as raw text (`serde_json` `raw_value`) →
   exact `Decimal` (invariant 1), never f64. REST klines `/api/v3/k`
   (`[open s, o, h, l, c, v]`, ≤ 10,000/page, no 1s) carry NO quote volume →
   estimated v × (o+h+l+c)/4 (avwap on MAX approximate). No band/caps
   published. Limits 1200 req/min (`max::default_limits`, 80%).
   `fetch-data` / `backtest` `--venue binance|max` (`backtest::HistorySource`
   per venue); cache under `data/{klines,instruments}/max/`.
   Live feed (`max::ws`): `MaxKlineStream` on `wss://max-stream.maicoin.com/ws`
   (`kline` channel, closed = `"x": true`, empty bars still close, `qv`
   exact; missing → estimated), CLIENT must ping (MAX drops after 130 s
   silent → ping every 30 s), stall = `binance::ws::stale_after`.
   `MaxWsConnector` + `MaxRestKlines` plug into `ReconnectingFeed` (same
   warm-up/backfill/reconnect rules). Ignored live test:
   `cargo test -p exchange live_feed -- --ignored`.
   `MaxPaperProvider` (`max::paper`) = MAX feed + PaperBroker
   (NextOpenFillModel, `fees`/`slippage`/`initial_cash` in first
   instrument's quote): paper on MAX = backtest model on live bars; no key,
   in-memory books (every run starts flat). Gated by `max::status::
   MarketStatus` (REST statuses, then public `market_status` channel;
   cancel-only → no submit, suspended → no submit/cancel, undocumented → no
   submit; channel down or silent 90 s (`SILENT_AFTER`) → last known kept, reconnect 1s→60s; status and
   filter changes logged, filters apply on restart; REST and ws filters
   agree, checked live 2026-10-28).
   Config `exchange.venue = binance|max` (default binance; whitelist must
   match venue). MAX: `[paper]` {initial_cash, fee, slippage_bps — strings,
   slippage required; fee optional: omitted = venue's own (`main::paper_fee`: MAX
   VIP 0 read at start, else 2026-12-21 rates; binance-us 0/0.02%; eToro CFD 0.15%;
   USDⓈ-M `usdm::commission` signed per symbol → `FeeTable`; OKX Regular tier; Alpaca 0; Bybit per pair class; Hyperliquid base tier), logged at start} required, no 1s, no rest/ws_url, `mode = "live"` /
   `--live` refused (`gate::decide_max`); `exchange.network` ignored.
   `cli::run_max_paper`: no creds, no close-out (nothing on MAX); books as every local paper run
   (Paper books below).
1p. **Paper books** (`[paper] persist`, default false = in memory, flat each run): every local paper
   route (`Route::is_local_paper`: MAX, Binance.US, OKX, Bybit, Hyperliquid, Alpaca, USDⓈ-M, eToro CFD;
   all via `cli::run_local_paper`) keeps books in `Route::paper_books_url` = `db.url` else
   `sqlite://data/paper-<venue>[-<name>].db`, stamped `paper` (`PAPER_NETWORK`), `books_lock`ed.
   `exchange::paper_books::WithPaperBooks` (inside `WithFillsMark`, `WithIndicators`): after each event
   fills + credits (Δrealized of Funding / Dividend → `funding` rows `funding-<ts>` / `dividend-<at>`)
   + split + `SavedAccount` (v1: `PaperAccount` + instruments) in one txn
   (`PaperAccountRepository::record_paper_step`, migration 9 `paper_account`; storage refolds touched
   holdings, ≠ broker position → `StorageError::Diverged`, nothing written); failed write stops the
   run. Start: `check_books` replay = holdings = saved positions, `Broker::restore_paper_account`
   (fresh broker, same initial cash + quote, open positions whitelisted + same leverage/mode, money
   identity within 1e-12: spot balance = initial + transferred + Σ(realized − basis); margin wallet +
   Σ isolated = initial + transferred + absorbed + Σ realized), else refused; no row but trades →
   refused. Working orders not kept (as reconcile). Fee/slippage may change. Strategy state + `[api]`
   as order runs (`observe_run`); `fills_mark` = last written trade. `audit` on paper books: offline.
   Pinned `backtest/tests/paper_books.rs` (spot, isolated, cross: every idle cut = uninterrupted run).
1d. **Binance.US** — venue `binance-us` (`exchange::binance::{US_VENUE,
   US_REST_URL, US_WS_URL}`; `PublicClient::binance_us`): same spot API,
   own host/books/accounts, no testnet (`testnet.binance.us` 404, 2026-12-21).
   Keyless REST + ws checked 2026-12-21 (same frames; legacy `MIN_NOTIONAL`;
   empty bars returned, not skipped). USD pairs halted 2023-07-14 →
   2025-02-19 (gap = delisting cut). `fetch-data` / `backtest --venue
   binance-us`; fee default (no key → no endpoint) 0 maker / 0.0002 taker
   from the 2026-04-22 announcement (press, unverified). Paper run:
   `Route::BinanceUsPaper` → `binance::us_paper::UsPaperProvider` (ws
   `US_WS_URL` + REST backfill in `ReconnectingFeed`, `StatusWatch`,
   PaperBroker over its filters; `[paper]` required, no 1s, no URL
   overrides; `cli::run_local_paper` shared with MAX). Smoke 2026-12-21: 1m
   buy_and_hold, buy on first bar, fill at next open. Orders:
   `Route::BinanceUsOrders` (mode live + network live + `--live
   --i-understand`; `gate::decide`) → `run_spot` with
   `BinanceConfig.exchange = SpotExchange::BinanceUs` (US hosts whatever the
   network, venue `binance-us`, no user stream: polls all working orders,
   no delist watch, no earn), keys `BINANCE_US_API_KEY` / `_SECRET`
   (`config::US_KEY_VAR`), books `data/live-binance-us.db`, audit on the US
   host; `gate::is_mainnet_host` counts `*.binance.us`. NEVER run against
   Binance.US (no account, no testnet): only a dummy-key start (`-2014`
   before any order) checked.
1e. **Revolut X** — `exchange::revolut_x` (venue `revolut-x`, `revolut-x:BTCUSD`
   = pair `BTC/USD`, path `BTC-USD`; reference github.com/revolut-engineering/
   revolut-x-api `revolut-x-api-for-llm.md`, read 2026-12-21). One host
   `revx.revolut.com/api/1.0`, no sandbox, no WebSocket; candles and pairs
   signed (keyless = last 100 trades + 5 book levels: `/candles` 401 keyless,
   checked). `RevxKeys` (env `REVOLUT_X_API_KEY` + `REVOLUT_X_PRIVATE_KEY`:
   PEM text or base64 body, `\n` escapes ok; key alnum only; Debug hidden):
   Ed25519 (`ring`, PKCS#8 v1/v2) over `ts + METHOD + /api path + query + body`,
   base64; test vector from OpenSSL. `RevxClient`: limiter 1000/min, query
   string built once (signed = sent), 401/403 → `Credentials`, 429 → hold 60 s;
   `pairs` (map; lot base_step, min qty min_order_size, min notional
   min_order_size_quote, tick = quote_step: unverified reading), symbol =
   base+quote (two pairs spelling it → refused); `candles` (100 per request:
   reference says 100 and 50,000; start ms, close = start + iv − 1, forming
   dropped, quote volume estimated as MAX, no-trade bar = mid, volume 0);
   `spot_fee` (fee tiers: current_tier, null → tier from 0). `HistorySource`
   (fee = account tier) → `fetch-data`/`backtest --venue revolut-x`; fee asset
   Received (unknown). Runs refused (`preflight`). Dummy key 2026-12-21 → 401
   "Unable to resolve API key" (form accepted). NOT run with a real key:
   `cargo test -p exchange live_revolut_x -- --ignored --nocapture`.
1f. **OKX spot** — `exchange::okx` (venue `okx`, `okx:BTCUSDT` = instId
   `BTC-USDT`; docs www.okx.com/docs-v5/en read 2026-12-23). Keyless REST
   `www.okx.com`: `OkxPublicClient` reads `/api/v5/public/instruments?instType=SPOT`
   once per client (OnceCell; symbol = base+quote, two spelling one → refused): tick
   `tickSz`, lot `lotSz`, min qty `minSz`, min notional 0 (none published), no band.
   Candles: strings, `[ts open, o, h, l, c, vol, volCcy, volCcyQuote, confirm]` newest
   first, `confirm` "0" dropped, quote volume `volCcyQuote`, 300 per request (docs;
   1000 asked → 300), paged back by `after`; within 1,400 bars → `/market/candles`,
   else `/market/history-candles` (1s: 3 months only). Bars `1s 1m 5m 15m 1H 4H 1Dutc`
   (plain `1D` = UTC+8 day). Limits per IP / 2 s: candles 40, history + instruments 20
   → one weighted window 40 (weight 2), 80%; 429 → hold 5 s. `code` ≠ "0" → `Venue`.
   `fetch-data`/`backtest --venue okx`; fee (endpoint signed) default 0.08% maker /
   0.1% taker Regular user (okx.com/fees, en-eu, 2026-12-23; OKX US 0.2/0.35;
   unverified), received asset; same for `[paper] fee` omitted. Paper:
   `Route::OkxPaper` → `okx::paper::OkxPaperProvider` (`OkxWsConnector`
   `wss://ws.okx.com/ws/v5/business` `candle<bar>`, only `confirm` "1" (once per bar,
   empty bars too), text `ping` after 20 s silence, SILENT_AFTER/stale as Binance, +
   `OkxRestKlines` in `ReconnectingFeed`; PaperBroker over OKX filters, pair not `live`
   refused at start, state not followed during the run); `[paper]` required, 1s ok, no
   URL overrides / key vars, `mode = "live"` / `--live` refused. Smoke 2026-12-23: 1m
   buy_and_hold, buy on first live bar, fill at next open. Pair state (`okx::status`):
   `StatusWatch(OkxStatus)` on every OKX feed (paper + orders), 60 s, `state` ≠ "live" →
   `TradingStatus { trading: false }`; unknown pair (51001) = not trading. Ws refusal of one pair (60018
   naming a subscribed `instId`; OKX answers each arg apart, checked 2026-12-25) → stream emits
   `TradingStatus { trading: false }` for it (other refusal / every pair refused → feed error; see
   Refused pairs, requirement 1). Orders (docs read
   2026-12-24): config without `[paper]` → `Route::OkxOrders(network)` (`gate::decide`:
   testnet/demo = OKX demo trading, live = three locks); books `data/<network>-okx.db`,
   instrument lock as spot. Keys env `OKX_API_KEY` / `OKX_API_SECRET` / `OKX_API_PASSPHRASE`
   (`exchange.key_env` / `secret_env` / `passphrase_env`, last OKX only). `okx::signed::
   OkxSignedClient` (one `Env`: Demo = header `x-simulated-trading: 1` on EVERY request incl.
   public reads (demo has own candles/pairs, 578 vs 1261 spot), Live never; demo ws
   `wss://wspap.okx.com/ws/v5/business`): base64 HMAC-SHA256 of ts (ISO ms) + METHOD +
   path?query + body; clock via `/public/time`; `check_credentials` `/account/config`: perm
   `trade`, acctLv 1|2, 50100–50120 → Credentials; limiter 60/2 s; 429/50011/50013/50061 →
   hold 5 s; `OKX_ORDER_REJECTIONS` (51008 funds, 51020 min, 51400/51410 cancel races, …) =
   order rejections, 51149 (timed out) not. `okx::broker::OkxBroker` = BinanceBroker rules:
   tdMode cash, clOrdId `tb<tag>o<N>`, journal before submit, market by base or quote budget
   (8 dp toward zero), `banAmend=true`, limit GTC/IOC/FOK; stops = algo orders (`POST /trade/order-algo`
   `conditional`, stop-loss leg only: `slTriggerPx`, `slTriggerPxType` last (spot's only, 51415),
   `slOrdPx` −1 market / limit (GTC; IOC/FOK stop-limit refused locally), market buy `tgtCcy`
   base_ccy; `trigger` not used: refuses tgtCcy, 51281); `algoClOrdId` `tb<tag>S<N>` (`S` after the
   lowercase run tag = stop row: `is_stop_client_id`), journal id = algoId; settle reads
   `/trade/order-algo?algoId` until `effective` (`ordIdList` / `ordId`), then polls that order;
   `canceled` / `order_failed` = ended unfilled; cancel `cancel-algos`, refused (51416 triggered) →
   re-read, cancel the placed order; reconcile reads S rows as algo first (algoId, else algoClOrdId;
   51603 with algoId = closed, warn: assumed code), orphan scan adds
   `orders-algo-pending?ordType=conditional`; audit resolves stop rows (≤ 200, 90 d) to their placed
   order; caps 500 orders (stops counted) / 100 stops per pair (paper too); vs paper (docs): stop
   already through last price refused (51278 / 51280), triggered order may be placed smaller on a
   short balance, nothing frozen while untriggered; algo endpoints weight 3; settle polls `/trade/order` + fills by ordId (`/trade/fills`
   ≤ 2 d else `/fills-history`), closed when ended and fills = accFillSz; 51603 = gone; fee =
   −`fee` in feeCcy (base → Base, quote → Quote; rebate / third ccy → error); account check
   (`cashBal` ≥ books per base) every 60 s idle. Reconcile (`okx::reconcile`, start + exit,
   Binance's Orphans/Phase). Audit (`okx::audit::spot`): holdings vs cashBal, stored trades
   vs fills-history (90 d), journaled orders' unstored fills = error. NOT run: the env keys
   answered 50119 "API key doesn't exist" under the demo header (2026-12-24: not demo keys)
   → no order ever sent.
1g. **Alpaca (US stocks)** — `exchange::alpaca` (venue `alpaca`, `alpaca:AAPL`, class
   `UsEquity`; docs docs.alpaca.markets read 2026-12-24). Key even for data (free IEX):
   `AlpacaKeys` env `ALPACA_API_KEY_ID` / `ALPACA_API_SECRET_KEY` (Debug hidden;
   `exchange.key_env`/`secret_env` ok), headers `APCA-API-KEY-ID` / `APCA-API-SECRET-KEY`.
   `AlpacaClient`: assets `GET /v2/assets/{sym}` on the key's account host (`Account::Paper`
   paper-api / `Live` api; 404 → UnknownInstrument, class ≠ us_equity refused): tick 0.01
   always (Alpaca allows 4 dp < $1: cent stricter), fractionable → lot 1e-9, min notional $1,
   else whole shares; no band. Bars `data.alpaca.markets/v2/stocks/bars` always `feed=iex`
   (free plan's only real-time feed: paper = backtest source; SIP not offered) +
   `adjustment=raw` (adjusted = later corporate actions = lookahead in scale; live raw), paged
   by `next_page_token`, numbers raw text, close = t + iv − 1 ms (day bar = NY midnight),
   quote volume = vw·v, unclosed bar dropped, no-trade bars omitted by Alpaca. Timeframes 1Min
   5Min 15Min 1Hour 4Hour (alignment unverified) 1Day; 1s refused. Limits 200/min (trading
   limit unpublished, same window), 401 → Credentials, 429 → hold Retry-After else 60 s.
   `fetch-data`/`backtest --venue alpaca` (`--alpaca-account paper|live`); fee default 0 (no
   commission; FINRA TAF / CAT on sells unmodelled); gap cut 120 h; `BacktestProvider` serves
   [Spot, UsEquity] (T+1 unmodelled: margin-account proceeds). Splits
   `config/splits/alpaca.toml` (eToro's 10 US splits, `at` = 20:00 NY: raw bars hold that
   evening's old scale), dividends `config/dividends/alpaca.toml` (SPY, QQQ only; others
   warned); both built in. Paper: `Route::AlpacaPaper` → `alpaca::paper::AlpacaPaperProvider` =
   `alpaca::feed::AlpacaFeed` (REST poll, not ws: ws minute bars only, silent while closed →
   stall, 1 connection on free plan; warm-up Backfill; poll 35 s after each boundary, grid
   min(interval, 1 h); newest new bar per symbol Candle, rest Backfill; failures as eToro
   feed) in `SplitWatch` + `DividendWatch` + PaperBroker; inactive/untradable asset refused at
   start, no MarketSession/halts; `[paper]` required, `[alpaca] { account, splits_file,
   dividend_tax (0.3) }`, no 1s, `mode = "live"` / `--live` refused. NEVER run against Alpaca
   (no key): canned HTTP only; `cargo test -p exchange live_alpaca -- --ignored`. Not built:
   orders, SIP, corporate-actions API, wizard entry.
1h. **Bybit spot** — `exchange::bybit` (venue `bybit`, `bybit:BTCUSDT` = symbol `BTCUSDT`; docs
   bybit-exchange.github.io/docs/v5 read 2026-12-24). Keyless REST `api.bybit.com`:
   `BybitPublicClient` reads `/v5/market/instruments-info?category=spot` once per client (OnceCell;
   no spot pagination): tick `tickSize`, lot `basePrecision`, min qty = lot (`minOrderQty`
   deprecated), min notional `minOrderAmt` (quote), no band. `retCode` ≠ 0 → `Venue`. Klines
   `/v5/market/kline`: strings, `[start, o, h, l, c, volume, turnover]` newest first, quote volume =
   `turnover`, 1000 per request, `start`/`end` inclusive, paged back by `end`; no closed flag (newest
   row = forming) → kept only if close < the reply's `time` (Bybit's clock). Bars `1 5 15 60 240 D`
   (UTC days); 1s refused (10001). Limit 600 req / 5 s per IP (80%); 403 (ban ≥ 10 min, also
   geo-block) or 429 → hold 10 min. `fetch-data`/`backtest --venue bybit`: fee cached per pair =
   published VIP 0 by class (help center 2026-12-24, unverified: fee endpoint keyed): crypto
   0.1/0.1%, fiat quote (EUR USD PLN AED …) 0.15/0.2%, adventure/xstocks 0.2/0.2%; received asset;
   unfetched → refused. Paper: `Route::BybitPaper` → `bybit::paper::BybitPaperProvider`
   (`BybitWsConnector` `wss://stream.bybit.com/v5/public/spot` `kline.<iv>.<SYM>`, only `confirm`
   true (~0.7 s after the bar), ≤ 10 topics per subscribe (an unknown topic refuses the whole
   request, `ret_msg` names only the first, checked 2026-12-25 → resent one topic per request
   (`<req_id>-k`); a one-topic refusal naming its topic → `TradingStatus { trading: false }`, rest
   stream on; naming none / unknown req_id / every pair refused → feed error), `{"op":"ping"}` every 20 s, SILENT_AFTER/stale as Binance, +
   `BybitRestKlines` in `ReconnectingFeed`; PaperBroker over Bybit filters with a `FeeTable`
   (`[paper] fee` else each pair's published rate); pair not `Trading` refused at start);
   `StatusWatch(BybitStatus)` 60 s per symbol, ≠ `Trading` or unlisted → `TradingStatus { trading:
   false }`. `[paper]` required, no 1s, no URL overrides / key vars, `mode = "live"` / `--live`
   refused; no orders built. Smoke 2026-12-24: 1m buy_and_hold, buy on first live bar, fill at next
   open.
1i. **Hyperliquid perps** — `exchange::hyperliquid` (venue `hyperliquid`, `hyperliquid:BTC` = coin `BTC`,
   class `Perpetual`, quote USDC; docs read 2026-12-25). Keyless `POST api.hyperliquid.xyz/info`:
   `metaAndAssetCtxs` once per client (OnceCell; case-insensitive coin, two matching → refused; kPEPE,
   0G names): lot = min qty = 10^−szDecimals, min notional $10, no band/caps; tick = 5 sig figs,
   ≤ 6 − szDecimals dp (`tick_for`) from today's markPx (none → finest). Margin tables → `Brackets`:
   rate = 1/(2·tier max leverage), cum = Binance's, table id < 50 = one tier, tier 0 ≠ maxLeverage →
   refused; liq price `px − side·margin/size/(1 − rate·side)` = same root as Binance FAQ →
   `margin::liquidation_price` reused; clearance 0. Not modelled: partial liquidation > $100k, backstop,
   fill worse than LP. `candleSnapshot` strings, ≤ 5000 newest per coin+interval, forming bar dropped
   (local clock, 2 s skew), quote volume ≈ v·(o+h+l+c)/4, no 1s. `fundingHistory` hourly (2023: 8 h),
   500/page, no price. Limits 1200 weight/min per IP, info 20, 80%; 429 → hold 10 s. Fee default
   0.015% maker / 0.045% taker base tier (unverified). `fetch-data`/`backtest --venue hyperliquid`
   (funding via `backtest::FundingHistory`; `PerpData` liquidation_fee 0 + brackets; no mark history →
   backtest on trade bar + warning; funding valued at bar open). Paper: `Route::HyperliquidPaper` →
   `HyperliquidPaperProvider` = `MarkWatch`(`hyperliquid::mark::MarkSampler`) ∘ `FundingWatch`(oracle price at poll) ∘ `StatusWatch`(delisted/unlisted =
   not trading, 60 s) ∘ `HyperliquidFeed` (REST poll 3 s after each boundary, not ws: ws pushes forming
   bars only, last push missed a bar's final trade 2026-12-25; tradeless minutes filled flat at last
   close, volume 0; warm-up ≥ 1000 bars back) + `PerpPaperBroker` (clearance `[perp] clearance` else 0).
   Mark (docs 2026-12-26: "Liquidations use the mark price", updated ~3 s): `MarkSampler` = one ws
   `activeAssetCtx` per coin (~1 s apart, changed or not; local arrival time, no REST weight, ping 30 s,
   silent 90 s → reconnect); `Marks::bar` = step function over [open, close] (open = sample in force,
   high/low incl. inside, close = last ≤ close), only if watched whole (first sample ≤ open, no gap >
   `MAX_GAP` 10 s) → `MarketEvent::Mark` before the trade bar; else warning + trade range (first bar
   always). Bias: sampled range ≤ venue's → paper optimistic on liquidation, never pessimistic.
   Config: `[paper]` + `[perp]` required (fills local only), leverage ≤ coin maxLeverage, cross refused
   on onlyIsolated, no 1s / URL overrides / key vars, live refused; no db/resume. Smoke 2026-12-25: 1m
   sma_long_short BTC, fill at next open, fee 0.045%. No signed client: no order ever sent.
1j. **Bar sources** (`--source tiingo|alpaca` on fetch-data / backtest / sweep, console "Bars from";
   `cli::sources`, `backtest::source`): a backtest's VENUE keeps filters, fees, fill model, asset class; a
   SOURCE replaces only its bars. `fetch-data --source` = `fetch_reference` (venue: filters + fee; eToro
   dividends) + `fetch_bars` (`BarSource`; every `HistorySource` is one) into
   `klines/<source>/<TICKER>-<iv>.jsonl`, ids `<source>:<TICKER>` (never the venue's cache).
   `DataDir::with_sourcing(BarSourcing)` reads the source series, `recut` to the venue id + day:
   `DayCut::NewYork17` (eToro: D = 17:00 NY D−1 → 17:00 D), `NewYorkMidnight` (Alpaca); trading date =
   UTC date of source open + 12 h; eToro `.RTH` drops bars not touching 9:30–16:00 NY. Venues etoro +
   alpaca only; tiingo 1d only; alpaca-on-alpaca refused. Ticker: `.RTH` dropped, Tiingo `.`→`-`,
   `--source-symbol V=T`. Warning "bars from <source> …, live and paper runs trade <venue>'s own prices";
   `run` has no --source. results.json `bars` required iff a command has --source. Raw prices only
   (adjusted = double-counted dividends/splits under our replay). Tiingo (`exchange::tiingo`, docs
   2026-12-28): `/tiingo/daily/<t>/prices`, env `TIINGO_API_KEY` (header, never URL), numbers from text,
   quote volume ≈ v·mean(ohlc), day kept 2 h after close (corrections to 20:00 NY), limiter 50/h; free
   plan = personal use, own token, cached bars not to be published. Checked: eToro SPY.RTH recast as
   Tiingo stamps → backtest = eToro's own exactly (12600.21119192). Never run with a real key.
1c. **eToro** — `exchange::etoro` (docs api-portal.etoro.com, read
   2026-11-18; OpenAPI v1.417.0). A broker: positions, not an order book.
   Keys `ETORO_PUBLIC_KEY` (x-api-key) + `ETORO_PRIVATE_KEY` (x-user-key),
   fresh `x-request-id` UUID (= order idempotency key), non-default
   User-Agent (Cloudflare 1010 otherwise); one user key = one account
   (demo key → `403 InsufficientPermissions` on real paths); demo paths
   splice `/demo/` (`Account::path`). Limits per user key /60 s (reference
   v1.454.0): market data 120, execution 20, info split by path
   (`InfoPool::of`: order info 60, portfolio 60, eligibility 20, costs 20,
   default 60: PATCH positions, trade history); `RateLimit-Remaining: 0`
   → pool waits `RateLimit-Reset` (80% budgeted per process, plus ≤ 1 request/s
   per pool: a startup burst under the minute budget got 429, 2026-11-19);
   429 → wait `Retry-After` (else 60 s) and resend, same request id, ≤ 3
   tries. Instruments resolved in batches (`instruments`: lookup by
   `symbols=` list, eligibility `instrumentIds` list, rates list; 50 per
   batch; checked on demo 2026-11-19), once per provider (`OnceCell`, shared
   by engine resolve, feed, broker, close-out). Several processes on one key
   share eToro's limit but not the budget.
   Instruments `etoro:<symbol>` by exact `symbol` (`/api/v2/market-data/
   instruments?symbols=`; search is prefix) + eligibility (`/api/v2/
   trading/info[/demo]/eligibility`): only the real asset (settlement
   real, long, 1x) → `AssetClass::Spot`, quote USD; no tick/unit step
   published → tick 1e-8, lot 1e-6 fractional (observed: every position eToro
   opened had 6 decimals; 1 whole), min notional =
   `minPositionExposure`. History (503 every symbol 2026-12-27/28 → `EtoroClient::history_or_recent`: 5xx → recent
   endpoint's newest 1000 bars cut to the range, 1d restamped + 1h only (4h kept as error);
   `Fallback { source, oldest, exhausted }` via `bars_or_fallback` → `fetch_bars` notes; stand-in after
   cached bars kept only if its oldest (before the cut) ≤ last cached open + interval, else
   `DataError::Hole` (25 h DST step refused unless overlapping), nothing written; quirks for users:
   doc/venues/etoro.md) `/api/v1/data/instruments/{id}/candles`
   (date range, exact strings, bid side, loaded daily); live-current
   `/api/v1/market-data/.../history/candles/desc/{iv}/{n}` (numbers read
   raw, forming bar dropped; daily bars = history's bars (O/H/L/C equal on every shared bar, SPY AAPL
   AAPL.RTH BTC 2022–26, checked 2026-12-28) but labelled 00:00 UTC of the day they end vs history's
   17:00 NY open → `market::daily_open` restamps (US DST rule; closed row label ≠ midnight → decode error; a row at/after the forming bar's open
   dropped, debug; forming row = 00:00 UTC too, SPY/BTC 2026-12-28),
   `market::closed_by` = past stamped close AND 17:00 NY (23/25 h bars at a clock change); 1h equal;
   recent 4h = UTC groupings of its own 1h, history 4h unverified). Volume often null → 0, quote volume 0 (no
   avwap). CLI `fetch-data`/`backtest --venue etoro` (fees in quote; gap
   cut default 120 h: markets close; warm-up = last N bars, not N×interval).
   Run (`etoro::{broker,feed}`): `run --paper` = demo account (network
   testnet/demo), real = live gate's three locks; books
   `data/<network>-etoro.db`, state + API as spot. `EtoroFeed` polls
   (warm-up `recent(history_len)` as Backfill; then `LAG` 5 s after each
   boundary by the wall clock (daily: every hour, `feed::poll_every`: 17:00 NY is an hour boundary) (sleeps ≤ 30 s at a time: a
   whole-wait timer stalls while a Mac sleeps — 2026-11-20 a daily run got
   no bar for 14 h), newest 5 closed bars, only the newest new one per
   instrument as Candle (older caught-up ones Backfill); closed market = no
   bar, not a stall; late bar older than delivered = dropped; failing >
   max_outage = error; a failed poll retried after 5 s doubling to 60 s,
   never later than the next boundary, warn once per streak). `EtoroBroker` (via `EtoroApi`, testable): accepts
   what `TouchFillModel::accepts` does (backtest = live); buy = open
   position (real, 1x), market, limit ≥ last close → market (an `mit`
   above the market waits for a rise, like a buy-stop: demo 2026-11-18),
   limit below last close → `mit` with `triggerRate`; a triggered `mit`
   runs as a NEW order: its own lookup stays 12 forever, it leaves the pnl
   `orders` list, and the execution order's lookup answers with the mit's id
   as `orderId` (demo 2026-11-18) → `triggered_execution` looks up each
   unseen position's `orderID` on the instrument (settle and reconcile;
   5 settles without a match → ended unfilled)
   (waits as status 12; cancel = `DELETE /api/v2/trading/execution[/demo]/
   orders/{id}` → 7), by amount (quote budget, market only; eToro's
   fee on top: budget overshoot ≤ fee) or units, poll `orders:lookup` by
   orderId (lookup by request id = 404 on demo) → fill per
   `positionExecutions` (units, avgPrice, fees); sell = close the account's
   real positions oldest first (whole when selling all; else
   `UnitsToDeduct`; eToro refuses < ~$10 deducted, error 776, async),
   poll `close-orders/{id}` → fill per closed position at `rate`, fee =
   units·rate − proceeds (cent-rounded), split by gross share; terminal
   unfilled = order dropped (warn). Limit sell above last close = take-
   profit (`PATCH /api/v2/trading[/demo]/positions/{id}` `takeProfitRate`,
   202 async) on the oldest free positions whose units sum exactly to the
   qty (else refused); at/below last close = market close. TP legs: one
   pnl read per settle; confirmed by stream `takeProfitUpdated` or the
   position's rate; refused (stream error, e.g. 1053 below a long's market)
   → dropped; position gone → fill from stream close (exact fee) else trade
   history (`/api/v1/trading/info/trade[/demo]/history`, fee unknown → 0,
   warn). Positions under our TP are excluded from market sells. Cancel:
   mit → DELETE; TP → PATCH `clearTakeProfit` (cancelling until the rate is
   gone; a fill that won the race is reported); market → refused. Market
   close fee = stream `closingData.fees` when it saw that close order, else
   derived. Stream (`etoro::stream`, started with the broker):
   `wss://ws.etoro.com/ws`, Authenticate {userKey, apiKey} (+ User-Agent),
   Subscribe `private:demo` | `private`; pushes `OrderEvent` (undocumented
   name) with `positionsExecutions[].closingData` {orderId, units,
   avgPrice, fees} and position `takeProfitUpdated` {takeProfitRate |
   errorCode}; heartbeat ~30 s; 90 s silence / drop → reconnect 1→60 s.
   Market data topics: `instrument:<id>` = live bid/ask (~1/s, strings,
   partial updates; snapshot has `IsMarketOpen`); `candle:<id>` refused as
   invalid (2026-11-18), so bars stay on REST (quotes would differ from
   the bid-side history candles). REST transport failures retried ×3
   (0.5 s, 1 s) with the same `x-request-id` (eToro's idempotency key);
   HTTP answers never retried. Order sent, HTTP failure: 401/403 =
   `Credentials` (row closed, run stops), 429 = run stops (row closed),
   other 4xx = rejection (row closed, body at warn, run goes on), 5xx =
   row left pending, run stops (may be placed; reconcile decides). Journal: each venue order a row (`<tag>-
   o-N`, closes `.c<k>`, take-profits `.t<k>` with id = position), fills by
   `open-<order>-<pos>` / `close-<order>-<pos>`. Reconcile (start + exit):
   rows without id closed (can't look up); opens waiting (11, 12) cancelled
   then polled to the end; a close at status 11 (WaitingForMarket) left open,
   `EtoroBroker::open` adopts unfinished `.c` rows as a working market order (base
   run-tagged id, size = books' holding, display only); TP rows cleared if the position is open, else
   recorded from history; positions in books but not in the account
   (closed outside: app, stop loss) booked from trade history (sell at
   closeRate, fee 0, warn, venue id `close-0-<pos>`, client `outside-<pos>`;
   units per position (trade units before a stored split × its ratio:
   `etoro::audit::split_scaled`, also in `etoro::audit::positions`) count a partial close's child against its parent,
   as the audit does: `audit::parents`,
   → recovered fills; not in history → stays a mismatch);
   then books ≠ account real units → refuse start
   (more: closed outside, not in history; less: opened outside / split).
   `Books` includes `AuditLog` (reads stored trades' venue ids). During the run
   (`with_account_check`, on in `EtoroProvider`): each new close time,
   nothing working, no fill this settle → pnl read; our positions gone from
   the account (a CFD short's stop loss, the app) booked from trade history
   as at start (`record_outside_closes`, returned as fills: paper's
   close-out parity); then any instrument's books ≠ account units → run
   stops (`account_matches`; one Info call per close time, history only
   when something is gone).
   Market sell plan (`close_plan`, checked before any leg is sent): units
   rounded down to the step; a partial close leaving < $1 (eToro: "remaining
   live position amount … < 1") closes the whole position; one deducting <
   `min_notional` (eToro error 776, MinPositionAmount) refused locally (a
   rejection the strategy handles, not an async refusal it retries).
   Precision audit 2026-11-18: Binance spot/futures LOT_SIZE + PRICE_FILTER
   published (MARKET_LOT_SIZE not checked locally: oversize = -1013
   rejection); MAX per-market precision published; eToro none (unit 1e-6
   observed, price 1e-8 assumed).
   History NOT split-adjusted, and mixes scales near splits (checked
   2026-11-18: NVDA 2024-06-06 1205 → 121; AAPL 2019-2020 single bars at
   1/4 price; NVDA.RTH 2024-06-06): backtests replay `config/splits/`.
   Live splits (`cli::splits`: `config/splits/etoro.toml` in cwd, else
   the copy built in via `include_str!`, + `[etoro] splits_file`; in
   `EtoroConfig.splits`): `exchange::split_watch::SplitWatch` (outermost
   on `market_feed`, so CFD paper too) delivers each just before the first
   event with ts ≥ at, drops those older than the first event; reconcile (start + exit) books the listed splits at ≤ now itself, interleaved by
   time with the fills it recovers (each split just before the first fill stamped ≥ at,
   rest after; rows closed after their fills are recorded): an order that executed
   before a split while the bot was down is stored old-scale before it; a recovered
   fill stamped before a split the books already hold → refused by name; `EtoroBroker::settle`
   on a Split: last close ÷ ratio (once), booked when no order of ours on it is
   working or just before a fill stamped ≥ at (position shows it meanwhile); a fill
   within 7 d after at whose price reads old (`Split::is_old_scale` vs pre-split close
   ÷ ratio, else latest close) booked rescaled (units × ratio, price ÷ ratio, fee
   kept); fill stamped before an already-booked split → run stops; `account_matches` accepts books = account·ratio or ·1/ratio
   within `SPLIT_GRACE_MS` (7 d) of a split (eToro's own adjust time
   unmeasured). Rule shared as `broker::split_in_flight` with the audit. Unlisted split → account check stops the run. Examples avoid split windows (AMZN.RTH, not NVDA.RTH).
   `limitIOC` not used: on demo a buy limited 3% below the ask filled at the
   ask (2026-11-18). Stock orders cost $1 each on demo. Demo 2026-11-18: hand
   round trip + sma_trend 1m run (buy, sell, stop) → books = account to the
   cent (realized −0.41540728 vs credit −0.42).
   `EtoroClient::quotes` (`/api/v2/market-data/rates`, ≤ 1000 ids,
   `realtime` flag: demo = realtime 2026-12-07) and `buy_costs` (what-if
   `POST /api/v2/trading/info[/demo]/costs`: USD lines `marketSpread`,
   `transactionFee`, …; places nothing; ≈ amount × quoted spread / ask;
   BTC: no spread line, 0.99% fee). Not used by runs yet.
   USD-priced only: `instrument` refuses conversionRateAsk/Bid ≠ 1
   (`/api/v1/market-data/instruments/rates`; BARC.L pence 0.013219, 7203.T
   yen). Market hours: `feed::MarketHours` wraps the feed, polls each
   instrument's `isCurrentlyTradable` (`/api/v1/market-data/search`;
   `isExchangeOpen` ≠ open: false for BTC) before the first event + every
   `STATUS_POLL` (60 s) → `MarketSession { open }` on change (closed ≠
   halted: eToro queues orders while closed, status 11 WaitingForMarket,
   filled at the open = backtest's next open, demo 2026-11-20; ctx.closed;
   `completes` skips a closed coin only when its newest bar is > 1 bar
   older than the deciding one: daily RTH bars closing after the market
   are still waited for, overnight 5m stocks don't hold up crypto), stamped
   with the next event; poll failure keeps last state. `AAPL` = eToro 24/5
   session (Sun 20:05 → Fri 16:00 NY, breaks 19:50–20:05 + 03:50–04:05 =
   not tradable → MarketSession; overnight spread ~19 bps vs ~1 bp RTH, demo
   buy filled 01:54 NY 2026-12-07; day bars = UTC days, volume unreliable),
   `AAPL.RTH` = regular hours. 2026-12-07: eToro's v1 close endpoint refused
   every body (`ExternalOperationData should be not null`, undocumented);
   working again 2026-12-08 (demo ETH open + whole close, status 3). Config `[etoro] w8ben_signed`
   (default false; etoro venue only): real account + eligibility
   `requiresW8Ben` + not declared → refused at start (demo exempt).
2. **Coin whitelist** — `config.whitelist: Vec<InstrumentId>` only universe
   bot trades. Plus `filters.min_24h_quote_volume` drops illiquid
   instruments: thin alts slip badly, may not fill — filter = safety
   feature. freqtrade pairlist idea — static list + volume filter for v1.
3. **SQLite now, MySQL later** — `storage` crate on **SeaORM** (backend-agnostic
   entities; switch `db.url` `sqlite://` → `mysql://`, no model changes).
   Repository traits wrap it; call sites never know backend. (sqlx lighter
   but per-dialect SQL; SeaORM chosen for MySQL path + migrations below.)
   **Money columns are exact-decimal TEXT (`varchar(40)`), never `DECIMAL`**:
   SeaORM on SQLite creates `DECIMAL` as `real(p,s)`, reads via `f64`
   (invariant 1). TEXT exact on both backends; cost: no SQL `SUM`/numeric
   `ORDER BY` on money — aggregate in Rust.
   Perpetual funding: `Ledger::record_funding(instrument, venue_id, amount,
   ts)` — `funding` table (migration 6), idempotent per (instrument,
   venue id), folds into the holding's realized P&L in the same txn.
   Splits: `Ledger::record_split(&Split)` — `splits` table (migration 8,
   unique (instrument, at), ratio TEXT): holding `apply_split` in the same
   txn, idempotent (`None`), no trade before `at` → predates the books
   (`None`, not stored), refused when trades on both sides are stored
   (later ones new-scale: books need a person); `AuditLog::all_splits`;
   `check_books(.., splits, ..)` replays each before the first trade at or
   after it.
   Call sites see only `TradeRepository` (append-only fill log) and
   `HoldingRepository` (current `Position` per instrument, cache of log),
   both in core types; `SqlStore` implements. Entities crate-private.
   Live fills via `Ledger::record_fill(fill, instrument)`: one
   transaction appends trade + folds into holding via `Position::apply`
   (storage folds, caller can't pass drifted position); `FOR UPDATE` on MySQL.
   Reads re-validate through core constructors: corrupt row → error.
   Venue fills via `Ledger::record_venue_fill(fill, instrument, venue_trade_id,
   client_order_id)`: idempotent (unique `(instrument, venue_trade_id)`), so
   restart can replay venue trade history safely. `trades.client_order_id`
   (migration 5) = journal's run-tagged id (`Fill.order_id` restarts `o-1`
   each run; reconcile-recorded fills carry client id there instead); NULL
   for paper and pre-migration rows (no exact link → not guessed).
   `recent_trades` → `StoredTrade { id, fill, client_order_id }`.
   `AuditLog` (read-only): `all_trades` (insert order = fold order, with
   venue + journal ids), `all_funding`, `all_orders`; `SqlStore::network`,
   `pending_migrations` read without writing. Audit (`trade-bot audit`,
   `cli::audit`): db `mode=ro` (old schema refused unless `--migrate`),
   keys from env or `--env-file` (as `config check`; never put in env),
   `exchange::audit::check_books` replays trades + funding from flat → must
   equal each holding exactly; open journal rows, trades without journal
   row, adopted `venue-…` = notes. Unless `--books-only`, account read
   (GETs only): `binance::audit::spot` (holdings per asset ≤ free+locked) / `usdm`
   (= positionRisk), both trade history from oldest stored id (`fromId`,
   ≤ `MAX_PAGES` 50×1000): stored ↔ venue same (third-asset fee by
   asset+amount), trades of journaled/adopted orders must be stored, others
   counted; usdm journaled ids without trades read as algo orders → actualOrderId; journaled orders without stored trades created ≤ oldest stored
   trade (all if none) looked up by `orderId` (≤ `MAX_ORDER_LOOKUPS` 200);
   usdm funding vs `/fapi/v1/income` FUNDING_FEE + SPECIAL_FUNDING_FEE from first trade/funding
   (horizon now − 90 d → older stored = note): amounts equal, venue
   payments all stored (bot owns symbol); `etoro::audit::positions`: units
   per position id (Σ open − Σ close of `open|close-<order>-<pos>`) =
   account's real 1x positions; a position off by exactly a split's ratio either way
   (books' splits + the run's list) within 7 d of it = note (`split_in_flight`), else error; positions closed whole in the books → in
   `trade[/demo]/history?minDate=` (day before oldest close; every page,
   `pageSize` 500: eToro's default page is 20; window ≤ 364 days,
   `broker::trade_history`, older closes = note) with same
   units (rows by `positionId`; a partial close = child position, counted
   against its parent via `parentPositionId`, else the shared opening
   `orderId` = books' `open-<order>-<parent>`: demo 2026-12-14), price differs = note;
   close fees uncheckable (history `fees` 0, `netProfit` = price gain only,
   20 demo closes 2026-12-03) → closes booked with fee 0 = note.
   Replay (`trade-bot replay`, `cli::replay`): why a run placed/refused an order. `--config` + `--at <UTC time |
   journal client id>` (time → last decision ≤ it), `--window-bars` 24, `--cash` (venue run required; paper books:
   initial + Σ(realized − basis)), `--fee` / `--slippage-bps` (default `[paper]`; no silent 0), `--db`, `--all`,
   `--json`. Books read-only (network stamp checked), cache only (no fetch). `cli::prepare_backtest` (split from
   `backtest_report`) builds the provider for [at − window, at + 3 bars) + warm-up; positions folded from books →
   `BacktestProvider::with_opening(Opening { positions, cash })` (margined run with an open position refused; a flat one's cash = the perp wallet / a hedge's spot cash).
   `backtest::explain::explain` = `engine::run` + recorder (hooks forwarded) → `Step` per event ts (events, fills,
   positions, open orders, indicators, overlay lines, routed signals, `Decided` with last close / market reference /
   budget units, `Refusal`). `explain::compare`: replay order ↔ journal row (instrument, side, created_at; eToro `<id>.c<k>` /
   `<id>.t<k>` legs grouped under `<id>`, fees per asset), fills totals + time gap; paper books by (instrument, side, ts); reproduced / differs / only in replay / only in books.
   Limits printed: model fills, fresh strategy state, cache ≠ live feed, working orders not carried, guards / kill
   switch / earn / engine-own exits not replayed. `replay backtest` = backtest flags + `--at`, trace only.
   Any error → exit 1. Checked on demo 2026-12-03 (5 spot dbs, eToro, USDⓈ-M after an 8-min
   sma_long_short run: position, trade, income ok). `OrderJournal` (`orders` table): row written
   `pending` *before* submit, `open` + venue id on ack, `closed` after last
   fill recorded → crash leaves row to check. `SqlStore::open` applies pending
   migrations; `bind_network` stamps db with network (testnet/demo/live),
   mismatch = `WrongNetwork` error: one db per network.
   `PaperAccountRepository` (migration 9 `paper_account`, one row): persisted paper runs (1p).
   `StrategyStateRepository` (`strategy_state`, migration 4): one row per
   strategy name = last `save_state` JSON + params hash + time + fills
   mark (migration 7; `AuditLog::trades_after` / `last_trade_id`). `cli::state`:
   params hash = SHA-256(name, params table); mismatch → fresh. Observer
   publishes changed state on `watch`, background task writes (engine never
   waits), flushed on exit; write failure = warning.
4. **Backtest** — `backtest` crate: load cached klines, replay as `MarketEvent`
   stream through engine, emit report (realized P&L, max drawdown, trade
   count, win rate, Sharpe). Fill model stated below, not hidden.
   `fetch-data` pulls closed klines + instrument filters from keyless
   `data-api.binance.vision` (`exchange::binance::PublicClient`, native-tls)
   into `data/klines/<venue>/<SYMBOL>-<interval>.jsonl` and
   `data/instruments/<venue>/<SYMBOL>.json`; only missing head/tail ranges
   downloaded, then offline. Reads re-validate (corrupt cache → error).
   Instrument file rewritten every fetch (incl. `price_band` from
   `PERCENT_PRICE_BY_SIDE`, else legacy `PERCENT_PRICE`; caps from
   `MAX_NUM_ORDERS` / `MAX_NUM_ALGO_ORDERS`; older files: none).
   Filters are today's, not historical — approximation (older, finer-tick
   prices: slipped fills rounded to today's coarser tick, e.g. SOL 2021 at
   ~1.84 with tick 0.01 ≈ 0.5% worse per taker fill). `KlineFeed` merges
   instruments ordered by (close_time, id). Warm-up like `run`: CLI backtest
   replays the last `--history-len` cached bars before `--from` first as
   `Backfill` (`BacktestProvider::warm_up_from_cache` / `with_warmup`;
   fewer cached → stderr warning); report starts at `--from`. Pinned by
   `tests/warmup.rs` (start at t3 + warm-up = fills of start at t0).
   Data check (`backtest::suspect_moves`, `BacktestProvider::all_candles`):
   before each run (CLI + console, `backtest_report`) bars where prev close →
   open/close or open → close moved > 30% by ratio (1.3×, either way) are
   warned per symbol (3 shown, rest counted), warm-up included; never
   corrected (splits unadjusted on eToro; real crashes move that much too).
   Delistings without lookahead (`backtest::listing`): announced ones from
   committed `config/delistings/<venue>.toml` (UTC `announced`, `at`,
   required `source`; replayed at announcement, candles from `at` dropped:
   reused symbol); unannounced stops: any gap > `--max-gap-hours` (48) or
   early end → cut (gaps starting before `--from` not: `cut_at_gaps_from`, halt the series came back from), `Delisting { at: last close + 1 ms }` at that close (no
   notice, holding stuck at last price; LUNA classic/2.0 splice, FTT halt,
   SRM end). Earn: `--earn-ratio r` → `PaperBroker::with_earn_ratio` keeps
   r·balance unspendable (as live `[earn]` sweep holds it); `--earn-apr`
   (needs ratio) → `Report::compute_with_earn` / `EarnModel`: simple interest
   on r·ledger cash between close times, added to equity (not cash), line
   "earn interest … assumed APR"; never measured (rates unpublished).
   Splits (`backtest::read_splits`, shared with live): committed
   `config/splits/<venue>.toml` `[[split]] symbols, ratio (text), at (UTC:
   US close of the last old-scale session), source`; CLI `--splits` (default
   that file if present) → `BacktestProvider::with_splits` events, note per
   split in the window; `Report` ledger applies them (units × ratio, mark ÷
   ratio, straddling bar marked via `Split::adjust`). eToro list: 10 US
   splits 2020–24 (AAPL, NVDA ×2 checked on cached bars). Pinned: runner
   `a_split_keeps_the_holdings_value`.
   Dividends (`backtest::read_dividends`): eToro bars NOT dividend-adjusted
   (2026-12-17: MSFT/AAPL RTH closes vs Nasdaq, ratio flat ~0.9984 2023–25
   while 2.7% paid; ex-dates drop in both; ~16 bps eToro-below offset until
   2026, unrelated). `config/dividends/<venue>.toml` `[[stock]] symbols,
   from (date: list complete from), source, dividends = [["YYYY-MM-DD"
   ex-date, "gross per share as paid, unadjusted"]]` → cut = ex-date 00:00
   UTC (trade dated the day before = entitled, after-hours included); CLI
   `--dividends` (default that file) + `--dividend-tax` (withheld from longs,
   default 0.3 = eToro without treaty; shorts gross) →
   `BacktestProvider::with_dividends(lists, terms)` (broker + report same
   terms); notes: per list n / from later than --from = warning; whitelisted
   symbol without a list = warning (eToro, or any list read). Pinned:
   runner `a_dividend_reaches_broker_strategy_and_report_alike`.
   Source: eToro itself (`EtoroClient::dividends`: instrument search
   `fields=…historicDividends`, keyed; stocks from 2010, ETFs/crypto none,
   `.RTH` twins none → base stock's; amounts split-adjusted to today, 4 dp).
   `fetch-data --venue etoro` writes `<data_dir>/dividends/etoro/<STOCK>.toml`
   (`cli::dividends::render`: rows ≥ `LIST_FROM` 2020-01-01 = splits list's
   coverage, × later splits back to bar scale, same-day rows summed, empty
   list = stock pays none; symbols [S, S.RTH]); ETF → note, list by hand.
   Backtest reads committed `config/dividends/<venue>.toml` + every cached
   list (stock in two = error); `--dividends` replaces both. Checked
   2026-12-17: MSFT/AAPL/NVDA 2020–26 = Nasdaq's unadjusted amounts exactly
   (84 rows; pre-2020 AAPL off ×7: 2014 split unlisted → why the cap);
   MSFT.RTH cfd sma_long_short 2023-07..2025: equity differs by exactly the
   dividend line (−4.44). Live (`exchange::dividend_watch::DividendWatch`,
   outermost on eToro's `market_feed`: every eToro run): known list =
   committed file (tree, else built in: `cli::dividends::for_run`) + eToro's
   list per universe stock (`EtoroDividends`, `.RTH` → its stock, ETFs none)
   polled before the first event + every `DIVIDEND_POLL` 1 h (failure =
   warn once); delivered just before the first event ≥ cut, cut before
   the first event = dropped; learned after its cut (eToro lists a
   dividend only once its ex-date passed: PCAR 2026-12-18 missing the day
   before) → stamped with the newest delivered ts (feed never backwards),
   booked on the position then, warn. Booked by the CFD paper broker
   (`CfdPaper.dividend_terms` ← `[etoro] dividend_tax`, default 0.3);
   `EtoroBroker` ignores it (account books: not yet). Committed `config/dividends/etoro.toml` = ETFs
   (eToro lists none): SPY (State Street distributions xlsx, 6 dp) + QQQ
   (Nasdaq API), 2019-01-01 (eToro's cache start) → 2026-09, = stockanalysis.com on every shared
   row; TLT, IEF, EFA (iShares distributions table, Total Distribution = income only 2019–26; =
   stockanalysis.com to 5 dp on shared rows; read 2026-12-28) and GLD (bullion trust: empty list) from 2019-01-01; eToro SPY.RTH vs Nasdaq unadjusted closes: ratio flat 0.9984
   2023–25 (unadjusted, as MSFT). Test `cli::dividends::
   the_committed_list_loads`. New distribution → add a row.
   Never inferred early from where data ends. `--delist-exit-hours`
   = engine exit. PaperBroker on Delisting: from `at` cancels the coin's
   orders, refuses new (as venue). Pinned by `tests/delisting.rs`.
   `BacktestProvider` = cached feed + PaperBroker(NextOpenFillModel), through
   `engine::run`; `run_backtest` → `Report` (all `Decimal`). Report keeps own
   cash ledger (broker has none) replaying fills vs candles; equity = cash +
   holdings at latest close, once per close time. Max drawdown = fraction of
   running peak (starts at initial cash). `min_cash` = lowest cash after each
   instant's fills (same ts = simultaneous; replay order must not decide
   it); report ledger independent of broker → negative = broker let overspend through (bug).
   Walk-forward (`cli::sweep`, `trade-bot sweep` = backtest flags + `--train-days`
   `--test-days` `--objective sharpe|return|calmar` `--max-combos` 200): params
   file + `[sweep]` (top-level key = array; cartesian, first key slowest);
   rolling windows step = test length, short tail dropped; every combo on
   train + test via `backtest_report`; pick = best train score (tie →
   earliest, unscored never; none → cash 0%); report per window pick vs
   median combo's test return, chained Π(1+r)−1 (each window flat from
   initial cash, holdings marked not sold: approximation), train → test gap.
   Per window the pick's deflated Sharpe (`cli::dsr`, Bailey & López de Prado 2014:
   Φ((SR − SR₀)√(T−1) / √(1 − γ₃SR + (γ₄−1)/4·SR²)), SR₀ = √V((1−γ)Φ⁻¹(1−1/N) + γΦ⁻¹(1−1/(Ne)));
   per-bar SR, N = combos run on train, V = sample var of their SRs, γ₃/γ₄ (Pearson) of the pick's
   returns; Φ Hart/West, Φ⁻¹ Acklam + Halley; paper's example 0.9004 pinned) + "DSR > 0.95 in k
   of n"; f64 (statistic, not money, never a decision); combos correlated → N overstated → DSR
   errs low.
   Backtest statistics (`cli::stats`, f64, display only like `cli::dsr`; `StatsArgs` flattened in
   `BacktestArgs`, `sweep` refuses them): `--benchmark SYM` = buy_and_hold of SYM, same cash/costs/period (`--benchmark-amount X` ≤ initial cash, default 99%: one
   quote-budget buy, set to the strategy's deployed amount for equal exposure; `--benchmark-leverage N`
   binance-usdm / hyperliquid only, default the run's; both need `--benchmark`; console `benchmark_amount`;
   a hedge's benchmark holds spot: `benchmark_args` drops `--leverage`/`--clearance` off perp venues)
   (`benchmark_args` / `benchmark_params`, shared with the console; drops kill switch, daily loss,
   `--depeg-exit`, `--depeg-exit-to`; keeps the depeg refusal and its symbol's filings), report + beta/correlation. PSR(0) +
   MinTRL always (Bailey & López de Prado 2012, `dsr::min_track_record`: 1 + (1 − γ₃SR + (γ₄−1)/4·SR²)
   (Φ⁻¹(0.95)/SR)², per-step SR, days = × mean step; none at SR ≤ 0; independent returns assumed).
   `--bootstrap N` (100..=100000): stationary block bootstrap (Politis & Romano 1994) of per-step equity
   returns, mean block ⌈√n⌉, SplitMix64 seed 1, 5–95% nearest rank of total return / Sharpe / max dd; with
   `--benchmark` paired steps on shared close times → strategy − benchmark. `--cost-sweep` (needs
   `--benchmark`; `cost_sweep.rs`): `BacktestArgs::cost_scale` (`#[arg(skip)]`) scales fee / venue
   `FeeRule::scaled` / every slippage rate / perp fee (not clearance) for both runs; edge = strategy −
   benchmark total return at k ∈ {0, 0.5, 1, 2}, 6 bisections of the first bracket ≤ 0 → "edge gone at ×g"
   | "behind holding even at 0 cost" | "still ahead at ×2". `--regimes`: step [t₀, t₁] labelled by
   benchmark's (else first symbol's) c(t₀)/c(t₀ − 200 d) − 1 (> +10% bull, < −10% bear, else sideways; no
   history → unknown), per regime time share, strategy vs hold compounded. Console: form fields + rows.
   `BacktestProvider` takes `initial_cash` = PaperBroker balance (first
   instrument's quote; other-quoted orders refused) = report start. Closed trade = sell; win = realized
   delta > 0. Sharpe = mean/sample-sd of per-bar equity returns × √(steps/yr
   of the equity curve itself: steps over span; 24/7 1h = 8760, daily stocks ~252), rf 0; `None` if < 2 returns or zero sd.
   `Report::with_risk_free(RiskFree)` → `excess_sharpe` (return − rate% at step
   start × step/365 d; CLI `--risk-free <rate key>`, `macro_data::risk_free`, cache
   fetched once if missing); `sortino` (downside dev √(Σ min(r,0)²/n)); `exposure`
   (steps ending with a position ≥ min_notional); `fees` (all fees in quote;
   slippage is inside prices).
   `cagr` (first → last curve point, 365.25-day years; None under `MIN_CAGR_DAYS` 90; end
   equity ≤ 0 → −1), `calmar` (cagr / max dd, None at dd 0; both via exp(ln x / years): display
   only), `longest_drawdown_days` (peak from initial cash until equity ≥ it again, or to the end),
   `profit_factor` (Σ gains / Σ losses of closing fills' realized, None without a loss),
   `expectancy` (mean realized per closed trade), `turnover` (Σ fill notional / mean equity per
   365.25-day year of the span), `var_95` / `cvar_95` (historical one-day at 95%: daily = each UTC
   day's last curve point, k = ⌈n/20⌉ worst returns, VaR = k-th worst loss, CVaR = their mean loss,
   no interpolation; None under `MIN_VAR_DAYS` 20); printed + console rows (not results page: hand-entered). `CashInterest { rate: RiskFree, share }`
   (`BacktestProvider::with_cash_interest` → `Report::compute_with_cash`; CLI
   `--cash-interest <rate key> [--cash-share r ∈ (0, 1], default 1]`, spot only:
   perp/cfd/hedge refused): positive ledger cash outside earn × rate% at step start
   × share × step/365 d → `Report.cash_interest` (in equity, never cash; line
   labelled assumed); no rate yet → 0 + warning. Measured SPY 2019–Dec 2026 full
   rate: sma_trend 16748 → 18375, hold 29037 → 29427 (no order fee, 2026-12-23): no edge (results
   `cash-interest-spy`).
   `--fee` optional (`cli::venue_fees`): omitted → per symbol the venue's own
   fee cached by `fetch-data` (`backtest::VenueFee`, `fees/<venue>/<SYM>.json`,
   rewritten each fetch via `HistorySource::fee`): MAX keyless
   `/api/v2/vip_levels/0` (VIP 0: maker 0.0008, taker 0.0016, 2026-12-21; fee
   page 403s bots), eToro `EtoroClient::order_fee` = what-if costs at $1,000 +
   $10,000 (same fee = `PerOrder`, ×10 = rate; sell assumed = buy; demo key =
   demo's schedule; demo 2026-12-21: stocks $1, ETFs 0 (SPY real buy fee 0),
   BTC 0.9901); eToro `--cfd` 0.15%; Binance spot nothing cached → 0.1%;
   binance-usdm / unfetched MAX/eToro symbol → refused. One note per symbol.
   `BacktestProvider::with_fees(FeeTable)` (spot + perp broker, not a hedge's
   futures side); `exchange::paper::{FlatFee, FeeRule, FeeTable}` (flat = quote
   per fill = per order: paper never splits). Console fee blank = same.
   `cli backtest --slippage-bps` (and `make backtest SLIPPAGE_BPS=`) required,
   no default: market order never fills at price decision saw; silent 0 hides cost.
   Zero-cost ceiling (2026-12-16, results `zero-cost-ceiling`): published
   strategies rerun at fee 0 / slippage 0 still trail holding (stocks +8–11
   points, gap 88–203 with dividends (2026-12-17); tsmom_long_short perp +25, gap 17) → maker execution /
   cost-aware banding not built: cost decides no verdict.
5. **User strategies** — implement `Strategy`, self-register via `inventory`.
   Config selects `strategy.name` + `strategy.params`. Trait
   provider-agnostic, so every user strategy runs in backtest free. Growth: import ladder above.
6. **Migrations** — SeaORM migration crate under `migration/`, run via
   `sea-orm-cli migrate up|down|fresh`. Every schema change = migration; never
   hand-edit live DB.
7. **freqtrade lessons applied** — config-driven; strategy decoupled from
   venue (via `Provider`); backtest/live parity core correctness property;
   event-driven design structurally prevents lookahead bias freqtrade only
   detects after fact with `lookahead-analysis`.

## Backtest fill model (assumptions are explicit)
Rules = `NextOpenFillModel` default (swap via `FillModel` trait in
Architecture).
Candle = four prices, can't tell whether high or low first. So:
- order only evaluated on candles opening after its `created_at`.
- market order → fills at **next** candle's open, taker.
- limit buy → first candle: open **<** limit (strict) → open, taker
  (marketable at submit). Else rests; fills at limit, maker, only if price
  trades **through** it (`candle.low < limit`). Touch at exactly limit = no
  fill (queue position unknown; order at last price just joins book).
  Later candles: never better than limit. Sell symmetric (`open > limit`,
  `high > limit`). IOC/FOK: first open or expire. No partial fills.
  Slippage on taker limit fill capped at limit — limit never fills worse.
- stop → triggers if `candle.high >= stop` (buy) / `candle.low <= stop` (sell);
  stop-market fills at stop, or open if gapped through, taker. Stop-limit
  never fills on trigger candle (path unknowable → worse case); limit from next.
- quote-budget market buy (`Size::Quote`, = Binance `quoteOrderQty`):
  broker sizes at slipped fill price — largest lot multiple with notional +
  quote fee ≤ budget. Spend never exceeds budget; too small → dropped.
- fee (taker/maker rate, received asset like Binance or quote) every fill;
  slippage (bps) taker fills only, rounded to tick against trader (0 bps too: an
  off-tick historical open is rounded, else budget buys fail filters and drop).
  `SlippageModel::apply(.., at)` = fill time (`Execution::time`: open or
  close of the bar; estimates: `next_open(order)` = created_at + 1 ms);
  `BpsSlippage::with_sessions(extended, overnight)` charges by
  `UsSession::at` (New York, US DST rule, no holidays: Regular Mon–Fri
  9:30–16:00, Extended 4:00–9:30 + 16:00–20:00, else Overnight). CLI
  `--slippage-extended-bps` / `--slippage-overnight-bps`, `[paper]`
  `slippage_extended_bps` / `slippage_overnight_bps` (default = day rate).
  eToro bars bid-side: per-side rate ≈ half the spread (what-if `costs`
  endpoint = quoted spread, checked 2026-12-07). Measured half-spread
  (demo quotes 12-07..18, bps): regular SPY/QQQ 0.2, AAPL/NVDA ~0.7, MSFT 1;
  extended 0.6 / NVDA 2.3, AAPL 2.9 / MSFT 5.1; overnight (122 reads, 5 nights, final)
  0.6 / NVDA 2.8, AAPL 9.1 / MSFT 11.4 → README table (12 bps overnight). Maker
  fills never slipped: limit can't fill worse than itself.
- PaperBroker refuses sells > holding − pending sells, and an order past
  the instrument's open-order caps (`exchange::check_open_count`, own
  working orders; BinanceBroker same, cancelling ones excluded), and what an
  optional `OrderGate` (`with_gate`: venue's live market status) says the
  venue would refuse (submit / cancel only; resting orders keep settling;
  backtest has no gate = always open). With balance
  (`with_cash`; backtest always) refuses unaffordable buy at submit like
  Binance `-2010` (→ `RunReport` rejection). Pending buy reserves max
  spend: quote budget = budget; limit/stop-limit = notional at limit +
  worse of maker/taker quote fee; market/stop by qty = last close (stop if
  higher) slipped + taker fee (no close yet → refused). Available =
  balance − reservations + pending market sells' expected proceeds (last
  close slipped, less fee): live market sell fills at once, buy right
  after spends it (rotations). Resting limit sells not counted. Sells
  never refused for quote. At fill buy checked vs ACTUAL cash (balance −
  other reservations, no unfilled sale counted); short but same-open
  market sells not yet settled (their coin's candle later in replay) would
  cover → buy waits (`deferred`, still open/cancellable), fills after them
  at its own candle, ts = that open; else / instant over → dropped
  unfilled (live `-2010`). Fills in live order, cash never negative.
- eToro (`TouchFillModel`, `BacktestProvider::with_touch_fills`, CLI
  `--venue etoro`): a limit at/through the last close at submit (buy ≥, sell ≤) is
  sent as market live → `OrderState::marketable` (`FillModel::marketable_is_market`)
  → next open, taker, as live; else its resting limit is market-if-touched — first candle
  open at/through the limit → open; else a touch (`low <= limit` buy,
  `high >= limit` sell) → at the limit, taker, slippage NOT capped at the
  limit (`FillModel::caps_at_limit` false: it executes at market). IOC/FOK
  limits and stops refused at submit (`FillModel::accepts`; eToro's
  `limitIOC` ignored its limit on demo 2026-11-18).
- **intra-bar ambiguity**: stop and target both in one candle →
  model can't know which first, assumes worse. Finer-timeframe
  replay = future. Backtest P&L = model output, never promise.

## Reference strategy
`ratio_hop` — coin-accumulation strategy from `ccxt/binance-trade-bot`: hold
coin strong vs peers, rotate `A → bridge → B` only when post-fee
ratio beats last-held amount of B, so unit count only ratchets up. Ships
**freefall guard the original lacks**: refuse rotating into coin down more
than `risk.freefall_pct` over last N candles, so reverse-greedy loop can't
accumulate coin collapsing to zero. Worked trait example, and
reminder: max units ≠ max value.
Params (`strategy.params`): `coins` (same bridge quote; first bought at
start with `quote_amount`), `fee` + `slippage_bps` (per-leg estimate;
slippage required, match backtest), `scout_margin`,
`freefall_pct` + `freefall_candles` (the `risk.freefall_pct` guard; lives in
params until config exists; `history_len` must exceed `freefall_candles`).
Evaluates once per close time when all coins' candles in. Est units of B =
lot(notional(lot(held A), sellpx A)·(1−fee) / buypx B)·(1−fee), sellpx =
close·(1−s) tick-down, buypx = close·(1+s) tick-up; rotate if
> baseline[B]·(1+margin), not in freefall, best ratio wins; leaving A sets
baseline[A] = units sold. Sell A, then buy B with exact proceeds
(quote budget → never overspends) once sell done: venue may split order
into many fills (paper never does; one settle may carry all), so `on_fill`
only sums, leg ends when something filled + no order of ours working on
coin open or cancelling (checked in `on_candle`, after event's fills; a
fill can beat a cancel and be reported after it). Leg that started
filling never cancelled as stale / stopped (would split holding). Leg
placed by that check skips its close time's evaluation (not yet in
`open_orders`: timeout 1 would mark it stale, cancel nothing, never
re-price). `order_type` required: `market` (taker,
next open + slippage; leg unfilled 2 evals → stops) or `limit` (GTC at last
close, maker, estimate without slippage; needs `limit_timeout`: stale buy
cancelled by id via `ctx.open_orders`, once cancel final re-priced at close
for budget − spent; stale sell cancelled, once final → keep holding if
nothing sold). Sell leg idle with something sold but a sellable rest of
the coin left (fill beat the cancel, or restart reconcile) → sell the rest
at last close first, then buy with all proceeds (never two coins; dust
rest = sold). Limit may never fill: real cost.
State (phase, baselines, last eval) saved each event, restored on restart
checked vs books: Holding needs coin sellable (`check_market` at last close when
known; before warm-up any lot, first decision re-checks: dust → fresh start); Selling + coin held → Holding
(reconcile cancelled sell, nothing sold); part sold → finish sell, then buy; Selling + coin gone → wait recovered fill → buy
with proceeds; Buying → re-place buy for budget − spent (recovered fills
counted) once nothing on coin can fill; Stopped →
Start. No/refused state: resume on most valuable sellable held coin
(baselines from that eval), else buy `quote_amount`. Flat start (every
backtest) unchanged.
Every built-in saves state (`builtin::STATE_VERSION` = 1): stateless ones
(sma_trend, sma_long_short, dual_ma_cross, donchian_breakout, atr_breakout, rsi_reversion, avwap,
volatility_breakout, rebalance, vol_target, bollinger_reversion, macd_cross,
ichimoku,
supertrend,
stochastic,
turn_of_month,
pair_reversion,
tsmom,
tsmom_long_short,
long_short_momentum,
risk_parity) only
version;
buy_and_hold `decided`; dca `last_period` + `buys`; funding_carry `rates`; funding_spread `rates` (per coin); momentum_rotation
`last_eval`; top_k_momentum `rebalanced_at` (null = never: old state rebalances
at once); trailing_stop `started` + track (side, extreme, last close time); grid stage, gaps,
dust. Checked by `backtest::check_restart` (any strategy; console *Check
restart*; cuts = close times, idle ones only, `while_holding` counts the
meaningful ones), run per built-in in
`crates/backtest/tests/restart.rs`: every strategy, every idle cut point
(no working order): run₁ + save → fresh strategy + restore + Backfill
warm-up + same broker → fills identical to uninterrupted run. New strategy
→ add a case. Exception: grid always has orders working (no idle cut), so
its property lives in `tests/grid.rs`: cut, cancel all (as reconcile),
restore → rebuilds the identical book. volatility_breakout: no idle cut
either (stop or exit always working); stateless, restart misses ≤ 1 bar's
entry. Harness shared: `tests/common`.

Delisting in strategies (engine exit is the backstop): `rebalance::completes`
skips coins past their delisting (else multi-coin strategies halt for good);
`portfolio::rebalance` targets any delisting coin at 0 (sold at announcement);
risk_parity renormalizes over the rest; top_k_momentum / momentum_rotation
don't rank it; pair_reversion never switches into it; ratio_hop leaves a held
delisting coin for the best other one without beating its baseline, never
rotates into one; grid winds down via its stop path. Single-coin built-ins:
risk refuses their buys, engine exit sells.

## Other built-ins
`buy_and_hold` — the benchmark every strategy is measured against: can't beat
it on same coin after costs → no edge. Params `coin`, `quote_amount`, `fee`,
`slippage_bps` (costs required, range-checked, unused). Decides once on coin's
first candle: flat → quote-budget market buy; already held (restart) → hold.
Never sells; rejected buy not retried. Keep minimal.
`dca` — dollar-cost averaging, `buy_and_hold` spread over time: fixed
`quote_amount` quote-budget market buy on coin's first candle, then first
candle *closing* in each new UTC `every` period (`hour`/`day`/`week` from
Monday/`month`, `builtin::calendar`, shared with avwap). Optional
`max_buys`. Order on coin working → retry next candle same period; rejected
→ uncounted, period stays used (no `-2010` loop). Never sells. Removes
entry-timing risk, not direction risk; fee + slippage per buy.
`sma_long_short` — `sma_trend` both ways: long above SMA·(1+band), short
below SMA·(1−band) if `allows_short` (perp), else flat (spot = sma_trend
sized in base). `notional` (quote) → lot(notional/close) base at entry; flip
= reduce-only close now, new side next decision from flat (a one-order
flip needs margin for both; refused after a loss → losing position kept);
spot exit reduce-only too; dust = flat; idle only (open or
cancelling → nothing). Stateless. Leverage/margin = broker's, unseen.
Funding + whipsaw costs both sides; pinned on a perp through the engine
(`backtest` runner test: 2x close, short, liquidated at 119.53, re-entry
refused for margin, equity 318.182).
`sma_trend` — one coin, long or flat (cash = defensive; v1 spot no short).
Long while close > SMA(`sma_period` closes, current bar included) ×
(1 + `band_pct`); cash below SMA × (1 − `band_pct`). Buy = quote-budget market
(`quote_amount`; `reinvest = true` → + the position's realized P&L from books, entry ≤ 0 = no buy:
fixed entry above what losses left = refused forever), sell = lot-rounded full holding. "Cash" = holding not
sellable under venue filters (`check_market`, every built-in) (dust from base fee counts as cash, else never
rebuys). No decision while an order on coin is open. `fee`/`slippage_bps`
required, range-checked, unused in decisions. `history_len` ≥ `sma_period`.

`momentum_rotation` — multi-coin, one bridge quote (else stops at `on_start`).
Once per close time when all coins' candles in (ratio_hop guard), none with
open order: return over `lookback` bars per coin (needs `lookback + 1`
closes each, else nothing); best (tie → first listed) is target if return >
`min_momentum` (default 0), else cash. Sell every held coin ≠ target (sells
first), buy target if not held. Entry = fixed `quote_amount`, not sale
proceeds: losing hop can't afford entry (backtest and live refuse,
`-2010`; stays cash). Bets winners persist; fails on sharp reversals, choppy
leadership. Dust = cash.

`macd_cross` — `dual_ma_cross` skeleton, level rule. MACD = EMA(fast) −
EMA(slow), signal = EMA(signal) of MACD; flat and MACD > signal → buy, long
and < → sell, equal → nothing. EMAs over fixed window of newest
3·slow + signal closes, mean-seeded (`indicator::ema_series`; whole-history
EMA would depend on where bounded history starts; seed weight < 1% at
12/26/9). `1 ≤ fast < slow`, signal ≥ 1. Whipsaws in ranges, lags turns.

`donchian_breakout` — `sma_trend` skeleton. Channel = highest high / lowest low
of `channel_period` candles *before* current (needs `channel_period + 1`).
Flat and close > high → buy; long and close < low → sell; edge → nothing.
Excluding current bar = what makes rule satisfiable (close ≤ own high), not
lookahead (bar closed). Bets breakouts continue; whipsaws in ranges.

`atr_breakout` — `sma_trend` skeleton, volatility-scaled. Window = last
`period` bars incl. current; ATR = `indicator::atr` (simple mean of true
ranges, needs `period + 1`). Flat and close > mean close + `entry_mult`·ATR
(Keltner-style) → buy; long and close < window's highest high −
`exit_mult`·ATR (chandelier, LeBeau) → sell; edge → nothing. Stop rolls
with the window (not a ratchet: old high leaves → stop drops). ATR because
noise is the constraint: fixed % too tight when volatile, too loose when
calm. False breakout ≈ (entry_mult + exit_mult)·ATR + round-trip costs.

`volatility_breakout` — Larry Williams, one coin, one-bar hold. Flat at a
close → buy `StopMarket` at close + `k`·(high − low) of that bar (24/7:
next open ≈ close; Williams used the open), quote → base at stop by risk
(gap fill spends a bit more). Long at a close → market sell all. Unfilled
stop cancelled + replaced same close (cancel routed first); live race can
fill both → next close sells all. Cancelling order on coin / own sell
working → nothing. Range 0 → no stop. Only built-in using stops (pins the
stop path, `tests/volatility_breakout.rs`). Cost: 2 taker fees + 2
slippages per trade; live stop at a fast breakout slips more than model.

`rebalance` — fixed `weights` (coin → fraction, sum ≤ 1, rest = cash, one
quote asset else stopped at `on_start`) of `capital`. Strategy can't see
balance (invariant 5) → own cash derived from books, stateless:
`capital − Σ(cost_basis − realized_pnl)` = net quote spent since books
empty (`builtin::portfolio`; BNB fee counted as quote → cash understated;
prior trades on same coins shift it). Once per close time all coins in,
nothing working/cancelling: any |weight − target| > `band` → all coins back
to target, market, sells first; buys ≤ cash + sells' est. proceeds
(close·(1 − fee − slip) − tick/unit), scaled together; filter-failing trades
dropped. Refusal (`-2010`: capital > account) → `portfolio::Backoff`: k
refused evals in a row skip next 2^k − 1 (≤ 63), fill resets, not saved
(restart retries). Volatility harvesting: sells rises, buys falls; trails a
one-way trend; costs per rebalance.

`vol_target` — one coin, `rebalance` machinery (`portfolio`, own cash from
books) with a moving weight: min(`max_weight` ≤ 1, `target_vol` /
(`indicator::return_sd` over `vol_period` returns × √(bars per 365-day
year of candle interval))); vol 0 → max. Each bar, nothing working: trade
to weight if > `band` off. Approx sqrt sets weight only; orders exact.
Bets on volatility clustering (cuts drawdown, not a return forecast);
late after crashes; trades as vol moves.

`ichimoku` — `long_flat` skeleton. `indicator::ichimoku`: tenkan /
kijun = high-low midpoints of last `tenkan` / `kijun` bars; cloud = span A
((tenkan + kijun)/2) and span B (midpoint of `senkou_b`) computed
`displacement` (default = kijun) bars back. Flat, close > cloud top and
tenkan > kijun → buy; long, close < cloud bottom → sell. Needs
displacement + max(periods) bars.

`supertrend` — `long_flat` skeleton. `indicator::supertrend`: hl2 ±
`mult`·ATR(`period`, simple), lower band only rises while close stays above
it, upper only falls; close < lower flips down, > upper flips up; recursion
over the newest `window` (default 100, ≥ period + 2) bars, seeded up
(fixed window: backtest/live/restart equal). Long while up.

`stochastic` — `long_flat` skeleton (shared single-coin helper: dust =
cash, no decision while order open). %K = (close − LL)/(HH − LL)·100 over
`k_period` (flat range → 50), %D = mean of last `d_period` %K
(`indicator::stochastic`, needs k + d bars: prev and current pair). Flat,
%K crosses above %D (prev ≤, now >) and %K < `oversold` → buy; long, cross
below and %K > `overbought` → sell. Mean reversion; knife risk.

`trailing_stop` — one coin, stateful. First candle flat → buy
`quote_amount` (already long → trail). Long (books: sellable, dust = out):
peak = highest close since long; close ≤ peak·(1 − `trail_pct`) → market
sell all. Out: trough = lowest close since out; close ≥ trough·(1 +
`reentry_pct` ∈ (0, 100]; a level past Decimal's max is never reached) → buy `quote_amount`. Side flip in books (or refusal) →
track restarts from current close (no `-2010` loop). Each decision folds
every history bar newer than last folded close time → Backfill (restart
warm-up, reconnect gap) still moves the peak. Restore takes state as is
(side flip handled by next decision). Drawdown cap; chop = round trips.

`risk_parity` — `rebalance` machinery, ≥ 2 coins (one quote), weights
moving: `exposure`·(1/sd_i)/Σ(1/sd_j), sd = `indicator::return_sd` over
`vol_period` returns (per-bar: ratios need no annualizing); any sd 0 → no
decision. Once per close time all coins in, idle (`portfolio::idle`).
Naive (no correlation). Lowers concentration, predicts nothing; trails the
winner; trades as relative vol moves.

`pair_reversion` — exactly 2 coins A, B (one quote), `portfolio`
machinery. Ratio r = close A / close B over last `period` aligned close
times (misaligned → no decision); population var v, d = r_now − mean:
d < 0 and d² > `entry_z`²·v → hold A; d > 0 and same → hold B (exact, no
sqrt); else keep held (books: more valuable sellable coin; none → cash).
Held = weight 1 of `capital`, other 0 → switch = sell + buy with est.
proceeds, one eval. Stateless. Plain ratio, not log. Always long the
pair's common move (no short); ratio trends → keeps buying the loser.

`top_k_momentum` — `momentum_rotation` with k slots on `portfolio`
machinery. ≥ 2 coins (one quote), 1 ≤ `k` < coins. Rank by close /
close[`lookback` ago] − 1 (stable: tie → listed first); best k with return
> `min_momentum` (default 0, > −1) get 1/k of `capital`, empty slot = cash.
Once per close time all in, idle; any weight > `band` off → all back to
target (rotation = sell + buy from est. proceeds, one eval). Overlays, all
optional (defaults = the above): `lookbacks` (instead of `lookback`,
exactly one) → momentum = mean of the windows' returns; `trend_period`
(≥ 2) → chosen only if close > SMA(n incl. current), a failing top-k
coin's slot = cash (not passed down); `weighting = "inverse_vol"` +
`vol_period` (≥ 2) → chosen share (count/k) split by 1/`return_sd` (sd 0 →
no decision; relative, not an exposure cut); `rebalance_every` (calendar
`Period`) → rank + rebalance only at first eval of a new period
(`rebalanced_at` = that eval's close, set when `portfolio::rebalance`
answers), between them `trail_pct` (needs schedule) sells the whole
sellable holding when close ≤ max close since `rebalanced_at` ·
(1 − trail), slot cash until next period (window from history:
`history_len` must span a period). Restart case with every overlay.

`tsmom_long_short` — MOP time-series momentum both ways, each coin
independently at its own close (no all-in sync). Sign of close /
close[`lookback` ago] − 1 (> 0 long, < 0 short if `allows_short` else flat,
= 0 flat); units = lot(`capital`/N · min(`max_weight` ≤ 3, `target_vol` /
(`return_sd`(`vol_period`) · √bars/365d)) / close), vol 0 → max_weight.
Held signed, dust = flat. Flip = reduce-only close of the whole position
now, new side next decision from flat (one flip order needs margin for
both; refused after a loss → losing position stuck, seen in a 2023
backtest). Exit / cut = `Signal::Reduce`; entry / growth = Submit;
same-side resize only if |Δ| > `band`·|target|. Stateless. Sizes from
`capital`, not wallet: 1x with capital = wallet → entries refused after
losses (329 in 2022–26); example 2x. Measured BTC perp 4h 2022–Jul 2026
2x: 2136 (dd 38%) vs hold 1x 997 (65%); 2022 1097 vs 369; 2023–26 2038
vs 2852. Ten perps (BTC ETH SOL BNB XRP DOGE ADA AVAX LINK LTC, same
params, `research/tsmom_perps.sh`, 2026-12-16): 10×1000 2022–Nov 2026
14816 vs hold 5418, 2023–26 14142 vs 19793, Sharpe 5/10; XRP, LTC −85–89%
then stuck (capital-sized entries refused for margin): no edge.

`long_short_momentum` — cross-sectional momentum, market-neutral, ≥ 2 coins
(one quote), 1 ≤ `k`, 2k ≤ coins. Only on bars with (close + 1 ms) / interval
≡ 0 mod `rebalance_bars` (default 1; epoch-aligned: stateless, restart-safe);
then once per close time all in (`completes`),
idle on all (`portfolio::idle`): rank tradable, non-delisting coins by close /
close[`lookback` ago] − 1 (stable: tie → listed first; any lacking history →
no decision); best k long, worst k short (flat if `!allows_short`), each
lot(`capital`/(2k) / close); others 0 (delisting closed reduce-only, halted
skipped); fewer than 2k rankable → as many pairs as fit. Orders via
`builtin::signed` (shared with tsmom_long_short: flip = reduce-only close
first, resize only beyond `band`), reductions emitted first. Stateless.
Restart + lookahead on the 3-coin spot fixture (long leg only).
`direction` = `"momentum"` (default) | `"reversal"` (ranks the negated return: long k worst, short k
best; ties listed order; restart + lookahead cases). Measured 24 perps 4h 2022–Nov 2026, 2x cross, fee
0.05%, 5 bps: 1-day lookback k 5 weekly −2.7% gross / −40.6% net vs hold −58.1%; walk-forward
lookback {6,18,42} × k {2,3,5} × rebalance_bars {6,42}: picks −94.22% net (median −83.17%), −88.23%
gross (median −56.03%), DSR > 0.95 in 0/15; momentum same grid −76.63% (median −15.29%): no edge
(results `short-term-reversal-perps`).

`turn_of_month` — `long_flat` skeleton, calendar rule. Window (UTC, a bar's
date = its close time's): bar day > days in month − `enter_days` (1–10) →
long; else long while fewer than `hold_bars` (1–15) bars of the new month
have closed, counted only if history reaches the previous month (a
history starting mid-month reads as outside: no buy on a short warm-up);
else cash. `calendar::day_of_month`. Stateless. Fixture
`turn_of_month` (760 1h bars over Jan 31 → Feb 1 1970) for restart.
Measured: eToro SPY 2020–2026 +30.4% vs hold +125.9% (dividends, no order fee, 2026-12-23), dd 8.7% vs 30.3% (in
market ~1/4 of the time; no excess return).

`tsmom` — Moskowitz/Ooi/Pedersen time-series momentum, long-only,
`portfolio` machinery, ≥ 1 coin (one quote). Per coin: close /
close[`lookback` ago] − 1 > 0 (= 0 → out) → min(`max_weight`, `target_vol`
/ annualized `return_sd` over `vol_period`) / N, else 0; needs
max(lookback, vol_period) + 1 closes for every coin. Once per close time
all in, idle. Trend + vol targeting = the two drawdown cutters our
backtests found. Chop, lag, trades as vol moves.

`funding_carry` — cash-and-carry, BACKTEST ONLY (`run` refuses it: a run
is one venue). Spot `spot` long + `perp` short, equal q. Funding window =
last `window` (2–500) `MarketEvent::Funding` rates of `perp` (state:
`rates` [[ms, "rate"]], restored; live funding isn't replayed); apr =
mean · (365 d · (n−1) / span). Decides on perp's candle, both in
(`completes`), idle (`portfolio::idle`). Flat, apr ≥ `enter_apr`, not
backing off → q = perp lot(min(`notional`, spot cash·(1−fee)·0.99,
futures wallet·`leverage`·0.9) / close); spot cash = `spot_capital` −
(basis − realized), wallet = `perp_capital` + perp realized (own books:
invariant 5; sizing only, broker decides). Hedged: apr < `exit_apr` or
close ≥ entry (|basis|/|qty|)·(1+`max_rise`) → perp Reduce buy + spot
sell. Lone leg / perp long → closed. Refusal → `portfolio::Backoff`
(unsized loop seen: 190 spot round trips 2023–26). Measured BTC 4h
2022–Nov 2026, 1000 spot + 500 futures 2x, enter 8% / exit 2% / rise 30%:
1601 (dd 1.09%), always-on variant 1624; funding paid 7.2%/yr of notional
but rally exits strand gains in spot, losses in futures (no transfer) →
hedge shrinks. Backtest: `BacktestProvider::with_hedge(HedgeSetup { perp,
wallet, fees })` → `split::SplitBroker` (spot PaperBroker + PerpPaperBroker,
routed by instrument; report starts from both wallets); CLI `backtest
--venue binance --perp-symbol S --perp-cash N --perp-fee r --leverage L`
(`perp_setup` shared with `--venue binance-usdm`). Restart property: unit
test (window saved/restored); the generic restart harness has no funding.
`transfer = true` (default false): before each entry `Signal::Transfer` splits its
books' total cash T so both legs fit the same notional (wallet = T·spot_use /
(spot_use + perp_use), spot_use = (1 − fee)·0.99, perp_use = leverage·0.9; skipped
within 1% of T; 8 dp toward zero); state `moved` (net to futures, refusal taken back in
on_rejected; no entry this decision → not sent, not counted; old state = 0). Measured same window: 1677.04 (notional 950), 1688.38
(uncapped) vs 1601.37 without, T-bills 1817.73: still no edge.

`funding_spread` — cross-sectional funding carry, market-neutral, ≥ 2 perps (one quote), 1 ≤ `k`,
2k ≤ coins. Each `MarketEvent::Funding` of a listed coin kept `window_hours` (1–8760; state `rates`
per coin [[ms, "rate"]], trimmed, unlisted dropped on restore). On `long_short_momentum::on_schedule`
bars (`rebalance_bars`), `completes`, `portfolio::idle`: rank tradable, non-delisting coins with ≥ 1
settlement in (now − window, now] by Σ rates (sum over time: 4 h / 8 h schedules compare; stable,
lowest first); short highest k, long lowest k, each lot(`capital`/(2k) / close); others 0 (delisting
reduce-only, halted skipped); orders via `builtin::signed`, reductions first. No funding replayed
before `--from` / live start → first decisions rank a shorter span. Restart harness has no funding →
unit test save/restore; lookahead with funding events. Measured 2026-12-26 (`funding-spread-perps`):
24 Binance perps 4h 2x cross walk-forward 2023–Sep 2026 picks +146% / median +80% vs hold +57%
(DSR > 0.95 in 2/15); 22 Hyperliquid perps Sep 2025–Dec 2026 picks −36%; funding collected in every
run, price leg (short crowded winners; Binance gain mostly VET/FIL/ALGO shorts) decides the sign:
inconclusive, not robust.

`dual_ma_cross` — `sma_trend` skeleton, two averages: flat and SMA(fast) >
SMA(slow) → buy; long and fast < slow → sell; equal → nothing. Level rule, not
cross event: first bar with `slow_period` closes buys at once if fast on top.
`1 ≤ fast_period < slow_period` checked at build. Fails in ranges (whipsaw,
lag).

`rsi_reversion` — one coin; the counterexample to the trend filters. Flat and
RSI < `oversold` → buy `quote_amount`; long and RSI > `overbought` → sell all.
RSI = v1 simple-average form (not Wilder) over last `rsi_period` changes
(needs `rsi_period + 1` closes): 100·G/(G+L); no losses 100, no gains 0, no
move 50. Bets on ranges; in sustained downtrend catches falling knife, holds
to the bottom (no stop, by design). Optional `trend_period` (Connors RSI-2):
buy only if close > SMA(trend_period closes incl. current; too few → no buy);
gates entries only, never exits. Dust = cash; no decision while order open.

`bollinger_reversion` — `rsi_reversion` skeleton. Window `period` closes incl.
current: mid = mean, var = population variance. Flat and close < mid −
`k`·sd → buy; long and close > mid → sell. Band test without sqrt: close <
mid and (mid − close)² > k²·var (exact; on the band ≠ below). Same knife
risk as rsi_reversion (no stop).

`avwap` — `sma_trend` skeleton, anchored VWAP instead of SMA. AVWAP =
Σ quote_volume / Σ volume from anchor bar through current (exact via
`Instrument::price_for`, not typical-price approx). `anchor` required:
`day` / `week` (Monday) / `month` = first bar of current UTC period (must
be in history, else no decision; month via Hinnant civil-date math);
`swing_low` / `swing_high` + `swing_lookback` = lowest low / highest high
of last N bars incl. current (tie → most recent). Long above
avwap·(1+`band_pct`), cash below avwap·(1−`band_pct`). Zero volume / no
anchor / order open / zero Σquote_volume (eToro: quote volume 0) → no decision. Dust = cash.

`grid` — one coin, spot grid. `grids + 1` levels split [`lower`, `upper`]
(`spacing` `arithmetic` | `geometric`, required); gap i buys
`quote_per_grid` at Lᵢ (GTC limit), its lot (net of base fee) sells at
Lᵢ₊₁. Build refuses `grids` outside 2..=1000, a grid whose levels overflow Decimal, or whose narrowest step doesn't clear two `fee`s
(Lᵢ₊₁·(1−fee)² > Lᵢ); `on_start` re-checks on the tick (levels rounded at
12 dp then floored, `powd` approximate), that each buy passes filters and
`grids` ≤ `max_open_orders` (one order per gap), else Stopped
(every stop logged `warn` with reason: stopped on candle 1 ≠ silent run). First eval: every gap buys, those above price marketable
(neutral opening). Order ↔ gap via `on_order` ids (paper order can fill
before visible); fills sum, gap settles when its order neither open nor
cancelling (split fills); refusal (`on_rejected`) → gap back, no new orders
until next fill (no `-2010` loop). Lot remainders → `dust`. Restart /
 fresh-start credit capped at the GROSS lot (not net of fee: on a quote-fee
 venue like eToro, a net cap left an unsellable crumb in dust). Venue price band (`price_band`, avg from
history): buy above top → placed at top, sell below bottom → at bottom
(marketable either way); buy below bottom / sell above top → gap waits
unplaced. Optional
`stop_price` < `lower`: close below → cancel all, once idle market-sell
all, Stopped. Restart (reconcile cancelled all; position already has
downtime fills): working gaps settled, squared with position (extra coin →
buys that were working, nearest price first; missing → sells that were
working, lowest first); unknown-id fills ignored; unsquarable → refused →
fresh start gives held coin to gaps above price. Bets on oscillation in
range; loses to trends both ways (bags all levels falling, sells out
rising). Edge unverified.

## Layout
```
Cargo.toml              workspace
crates/
  core/        (package `bot-core`: `core` clashes with Rust built-in) Price/Qty/Notional, ids, Instrument, Candle, MarketEvent, Signal, Order, Fill, Position
  strategy/    Strategy trait, Context, inventory registry, `script` (features `rhai`,
               `lua`: script strategies), built-ins (atr_breakout, avwap, bollinger_reversion,
               buy_and_hold, dca, donchian_breakout, dual_ma_cross, funding_carry, funding_spread, grid, ichimoku, long_short_momentum, macd_cross,
               momentum_rotation, pair_reversion, ratio_hop, rebalance, risk_parity, rsi_reversion,
               sma_long_short, sma_trend, stochastic, supertrend, top_k_momentum, trailing_stop, tsmom, tsmom_long_short, turn_of_month, vol_target,
               volatility_breakout)
               `indicator` (shared, window of newest bars only: ATR = simple mean of
               true ranges, not Wilder: Wilder depends on where bounded history starts;
               return_sd = sample sd of simple returns, approx. sqrt: sizing only;
               stochastic / stochastic_k, supertrend (fixed-window recursion),
               ichimoku (displaced spans: past data only) over `&[&Candle]`;
               ema_series = mean-seeded EMA, callers pass a fixed newest window)
  exchange/    Provider + MarketData + Broker traits; binance{testnet,demo,live}; paper broker; binance ws;
               max (MaiCoin: public data + kline ws so far)
  engine/      shared event loop (backtest + live)
  backtest/    kline loader, BacktestProvider, runner, report
  storage/     SeaORM entities + repositories
  api/         read-only HTTP API (axum): /status /positions /open-orders /orders /trades;
               no write route ever (orders only from strategy via risk; UI read-only, owner 2026-12-28);
               `vendor/` = TradingView Lightweight Charts 5.4.0 (npm tarball sha512 = dist.integrity, file
               sha256 pinned by test; LICENSE + NOTICE + SOURCE) served by `api::vendor::routes()` from API
               and console (no CDN); chart pages keep `attributionLogo` + NOTICE link. `/candles` =
               `CandleHistory` (last history_len bars per instrument from snapshots' `last_candles`, deduped;
               split not rescaled until restart); dashboard chart: /candles + SSE newest bar, /trades fills
               as markers, working orders + avg entry as price lines
  cli/         binary: run | backtest | sweep | fetch-data | fetch-macro | config | migrate | console | audit | research | replay
               (`research`: `trade-bot research --symbol S` = dated note on one stock:
               facts computed here (`Fact` F1..: split-adjusted cached daily bars, isolated
               30% spikes dropped + noted; 1/3/5 y returns, 52-week range, max fall, vol;
               benchmark (`--benchmark` SPY) same windows cut at the stock's last bar; trailing
               dividends of the symbol itself + yield; SEC companyfacts with env
               `SEC_USER_AGENT` (never stored; cached 1 d `data/research/sec/`): 3 fiscal years
               revenue / net income / operating cash / diluted EPS (10-K, frame CYyyyy, newest
               tag wins, raw text → Decimal), growth, margin, last 4 quarters revenue + net
               income (frame CYyyyyQn only: Q4 never derived as FY − Q1..Q3) + revenue growth vs
               the same frame a year earlier; newest cached VIX / tbill_3m / ust_10y; backtests
               via `backtest_report` with args parsed by the `backtest` parser (offline:
               buy_and_hold + sma_trend SMA 50 band 0 reinvest, 1d, last 5 y or the cache, starting 60
               kept bars after the last dropped spike; cash 10000, entry 9000, venue's cached
               fee, 5 bps, dividends replayed): total return, max fall, Sharpe, time in market,
               refused orders, labelled model output; `--no-backtests`; failure = note) →
               Claude (`anthropic` crate, beta messages, `--model` default claude-opus-5-6,
               adaptive thinking, effort high, server-side `fallbacks: default`; text after the
               last `fallback` block) writes prose citing `[Fn]`; `check`: every number in a
               sentence (table row = one sentence) must be in a cited fact's label/value/date;
               unsigned matches either sign, `-`/`−` needs a negative fact, `+` a non-negative
               one (word flips not caught; en dash and parentheses never signs); one retry with
               problems (append-only), else `<note>.rejected.md` + exit 1; `--facts-only` = no
               API call; after a call one stderr line: tokens + USD at list price (opus-5-6/5-5
               $4/$20, sonnet-5-6/5-5 $2/$10 per M; other models tokens only); tests use the
               SDK's MockHttpClient, never the API)
               (`macro_data`: VIX (Cboe CSV), S&P 500 vs 200-day mean (FRED SP500, 10 y
               served), HY OAS (FRED BAMLH0A0HYM2, 3 y served); long stand-ins (licence
               cuts leave no crisis to test on): nasdaq (NASDAQCOM 1971, shown vs 200-day
               mean), baa10y (BAA10Y 1986), stlfsi (STLFSI4 weekly 1993); rates (full
               history): fed_funds DFF, tbill_3m DTB3, ust_2y DGS2, ust_10y DGS10,
               curve_10y2y T10Y2Y, curve_10y3m T10Y3M, real_10y DFII10, breakeven_10y
               T10YIE (H.15: known = next weekday + 2 d), usd_broad DTWEXBGS (H.10 weekly
               Monday: known = following Monday + 2 d); vix3m (Cboe VIX3M 2009, page shows
               VIX/VIX3M), crypto_fng (alternative.me 2018, known D + 1), stablecoins
               (DefiLlama totalCirculatingUSD peggedUSD, $bn, JSON number read as text, revised
               by source), net_liquidity (FRED WALCL − WTREGEN − RRPONTSYD at or before, $bn,
               weekly Wed, known D + 3), `macro_data::Release`; Cboe base cdn-api.cboe.com; Stooq refused
               (JS bot check); keyless; cache stamped by described day → to strategies
               only via backtest replay with the D + 2 d rule (see Indicator above); cache `data/macro/<key>.csv` keeps rolled-out rows, download
               wins per date; header checked; CNN Fear & Greed refused (blocks non-browsers))
               (`config list|init|check`, `configure.rs`: examples embedded
               (`EXAMPLES`, test = dir = registry); `check` = `preflight::route`
               (gate, overrides, funding_carry; shared with `run`) + loader +
               key env names (never values) + API token + strategy build +
               kill marker, every refusal reported, nothing connected, exit 1;
               `--env-file` = keys from the service's file only (mode 600,
               `KEY=value` subset systemd and `sh .` read alike);
               `init` without `--strategy` / `-i` = `wizard.rs`: questions on
               the example via `toml_edit` (comments kept; param help = its
               comment; type of the example's value; coins renamed by position;
               floats refused; eToro: market stocks|crypto, stocks → hours
               regular (`.RTH` suffix) | extended, default tickers + 1d),
               written only once it loads + route + build ok,
               paper only (never live network/mode), no keys asked)
               (`console`: axum on loopback only, page `console.html` embedded;
               My bots (`console::bots`): `<data_dir>/bots.json` {name, url base, token_env}
               (PUT checked; only listed bots asked, GET /status /positions /quotes server side,
               3 s timeout, token from the named env var, never stored) → per bot P&L (qty·mark −
               basis; mark = quote if newer than last bar, else close), totals per quote currency
               (venue/suffix, no FX), tripped kill markers; per venue (`venue_shares`: value per (venue,
               currency) over answering bots, share of the currency total, 4 dp; `missing` = unanswered
               bots, never counted; warn threshold localStorage `bots:venue_warn` 50%, colour only); page refreshes every 15 s;
               services (`console::services`): `GET /api/services` = what `service install` wrote
               (`service::installed`: template shape + `run` argv; nothing else nameable) + state
               (`service::query`: `systemctl --user show` / `launchctl print` + `ps -o etime=`), kill
               marker, linked bots.json entry; `POST /api/services/{name}` {action start|stop|restart,
               confirm} → 202, one action per service at a time (409), fixed argv via `service::Runner`
               (tests: fake): systemd `reset-failed` + `--no-block`, launchd kickstart/bootstrap/bootout;
               stop only via the manager (SIGTERM → close-out; console never signals); start refused
               while the marker exists (409) and, live service (`--live` argv), unless confirm = name (400);
               other OS → unsupported;
               catalog / scripts get+put / example params / check / lookahead
               (`check_lookahead`) / restart (`check_restart`; both 10 cuts,
               decision bars only, `meaningful` flag) / backtest via
               `backtest_report` (= `backtest` command) + buy_and_hold benchmark
               (both with `risk_free`, page default `tbill_3m`: sortino, exposure, fees, excess Sharpe;
               optional `cash_interest` + `cash_share` = `--cash-interest`, row "Cash interest (assumed)";
               strategy also `Report::versus` benchmark: beta, correlation over shared close times);
               guard: Host = own loopback addr, Origin same, writes JSON only;
               chart: `GET /api/bars` (cache only, ≤ 5000 per page, `next`, decimal strings; optional `source` +
               `source_symbols` → read as `backtest --source`, overlays too; console + `/chart` pass the last
               backtest's source); backtest answer
               adds `trades` (`Report.trades` TradeLine: kind, realized, order; liquidation = id never placed;
               from `RunReport.placed`), `drawdown`, `overlays` (`Strategy::overlay` per bar, ≤ history_len bars
               up to it); `/chart` = full-window terminal view (`console/chart.html`: symbol search, interval
               buttons, candles/bars/line, crosshair legend, equity/drawdown panes, form/report/fills panel,
               click → scroll; dark default; only POST /api/backtest); report figures rounded half away from
               zero (`console::fixed`; Decimal `{:.2}` truncates), curve points too (`chart::cents`);
               installable (PWA: `api::app` manifest + icons, shared with the
               dashboard; no service worker); `--app` = `console::window`
               (Chrome/Edge/Brave/Chromium `--app=`, else default browser) +
               stop when no page holds `/api/alive` (SSE) for 30 s (first: 120 s);
               port busy with a console (manifest name) → new window only;
               writes only `<scripts_dir>/<[a-z0-9_]{1,64}>.rhai` and `<data_dir>/bots.json`, and starts/stops installed services; one backtest at
               a time; no keys, no orders; `Report.equity_curve` for the chart;
               run config: POST `/api/config/step` {answers} = `wizard::step`:
               replays answers through `wizard::build` (shared with `config init`;
               `Prompt` records question, options/labels, notes, refused answers)
               → next question | done {toml, findings, backtest hint} | stopped;
               writes nothing, keys asked never (key FAIL shown as a note);
               market panel: GET `/api/macro` (cache, + `about` tooltip text per series;
               dashboard.html `IND_ABOUT` = raw-value copy, test keeps keys complete) + POST `/api/macro/refresh`
               (one at a time, failed source keeps cache + error); thresholds
               (warn/alert, bad above|below) in localStorage, colour only;
               page refreshes when cache > 12 h old)
migration/     SeaORM migrations
strategies/    script strategies (`sma_trend.rhai`, `sma_trend.lua`: reference ports, tested vs built-in;
               `regime_trend.rhai`: indicator-gated example)
config/        config.example.toml (committed); *.local.toml (gitignored). Env (BOT_*) overrides file.
  splits/      `<venue>.toml`: stock splits replayed by backtests and live runs
  examples/    one runnable config per built-in (`<strategy>.toml`, paper/testnet), README
               `etoro/`: venue examples (demo configs + `params/<strategy>-<what>.toml`),
               tested by `venue_examples_load` (not part of one-per-strategy)
data/          downloaded klines, per-network run dbs (gitignored)
.github/       ci.yml (`make check` + deploy configs via each tool's image + container +
               `macos-app`: universal TradeBot.app every push, artifact 14 d), release.yml
               (tag `v<workspace version>` → `trade-bot` for linux x86_64/arm64 gnu,
               macOS arm64/x86_64, windows x86_64; `cli --features vendored-tls,rhai`
               (static OpenSSL + script strategies; archive ships `strategies/`);
               archives `trade_bot_<os>_<arch>.<version>.tar.gz` (windows `.zip`;
               os linux|darwin|windows, arch amd64|arm64) + macOS `TradeBot.app`
               (`trade_bot_darwin_universal.<version>.app.zip`: job `macos-app` lipos
               the two darwin archives' binaries; `deploy/app/`; install.sh `APP=1`) +
               SHA256SUMS on a GitHub release), pages.yml
               (site/ → GitHub Pages sc0vu.github.io/trade-bot on push to main)
site/          static project page (index.html, no build; install.sh,
               vps-setup.sh served from it, shellchecked in CI); strategy table and
               safety claims mirror README: keep in sync. results.html renders
               results.json (every measured result, no-edge ones kept: rows
               strategy/benchmark, return = final/start checked, commands parsed by
               `Cli`, params built per strategy: `cli::results_page` test) → new
               measurement = add an entry there, not only prose
research/      scripts behind published results no example covers (term_hold.rhai,
               fng.rhai, vix_term_nasdaq.py, macro_gates.rhai: curve / real-yield / Baa
               gates on sma_trend, no edge 2026-12-20; dex_cex/: DEX↔CEX arbitrage measured 2026-12-25, not viable for a retail bot, Hyperliquid–Binance funding carry 2.1–3.3% APR < T-bills; fomc/: pre-FOMC drift SPY 1h 2019–26 +21 bps/meeting gross (t 2.3), placebo p ≈ 0.11, +10.7% vs hold +190.4%: no edge (Fed calendar published ≥ 1 y ahead → not lookahead); vol_managed.py + vol_target WF on SPY daily: picks +54% vs hold +113%, dd halved: risk only (vol_target annualizes daily by √365); oi_positioning/: data.binance.vision futures/um metrics (OI, L/S, taker ratio) on 6 perps, IS 2022–24 / OOS 2025–26, nothing survived, no edge 2026-12-28; etf_rotation/: SPY/EFA/IEF/GLD dual momentum + risk parity on fallback bars 2024-02..2026-12, WF 365/90: DM+trend picks +37.0% vs SPY +29.1%, beat median 1/7, bootstrap lead −45..+160 → inconclusive; risk parity dd 7.3% vs 18.2%, +34% vs +49% → risk only (2026-12-28); net_liquidity.rhai: hold/trend gated by net liquidity, WF BTC 4h gated hold +143.6% vs hold +350.1%, QQQ +117.2% vs +165.8%, no edge 2026-12-28); not strategies to run
Dockerfile     debian + rustup (toolchain pin), system libssl, `--features rhai`
               (+ `strategies/` at /app/strategies); `run --paper` default,
               books in volume /app/data; live only via typed command (invariant 7)
render.yaml    worker, frankfurt (Binance 451s US IPs), disk /app/data (books survive;
               no overlapping instances), maxShutdownDelaySeconds 120 (close-out)
deploy/        service/ (systemd + launchd templates for `trade-bot service`);
               app/ (TradeBot.app: `launch.sh` starts `console --app` in
               ~/trade-bot (TRADE_BOT_HOME), examples from the bundle;
               Info.plist, `build-macos-app.sh`, `make-icon.py` → api's icons;
               ad-hoc signed only);
               vps/ (user guide + cloud-init.yaml → `site/vps-setup.sh`: any
               provider, root once: user `trade-bot`, SSH keys copied (KEYS_FROM,
               options stripped), install.sh, enable-linger, ~/bot; never keys,
               no ports/firewall; user adds `~/.trade-bot.env` after login);
               Prometheus + Alertmanager + Loki/Alloy (tails `[log] file`) + Grafana
               compose, alerts.yml (+ promtool unit tests alerts_test.yml), dashboard;
               keep in sync with metric names and log keys (cli test pins alloy keys)
doc/           architecture.md (human-facing; update with design changes), fault-matrix.md (fault-injection matrix:
               case × venue → test names, each checked by `exchange::fault_matrix::every_listed_test_exists`:
               rename a test → update the page), venues/README.md (capability matrix:
               implemented / verified on demo / real money, dated; keep in sync with README, site, this file),
               venues/etoro.md (eToro API
               behaviour, dated; add each new observation),
               scripting.md (Rhai API for script writers; its example
               is run, keep in sync with script/rhai.rs), builtin-strategies.md
               (adding a Rust built-in: rules, state, tests, docs checklist)
README.md      user-facing overview, quick start, config, limitations
```

## Commands
`make` lists targets (`etoro-stocks-data` / `etoro-stocks-backtest`: eToro stock examples
vs buy-and-hold SPY; `macro-data` / `macro-backtest`: VIX/S&P-gated trend vs plain vs hold; `HISTORY_LEN` optional; `check` = fmt-check + lint + doc + test, run before commit;
`migrate-*`, `fetch-data`, `backtest`, `run-paper`; vars `DATABASE_URL`,
`VENUE` (binance|max), `SYMBOL`, `FROM`, `FEE`, `INITIAL_CASH`, …). No live target on purpose: `--i-understand` must be
typed per run (invariant 7). Raw equivalents:
```
cargo run -p cli -- fetch-data --symbol BTCUSDT --interval 1h --from 2024-01-01   # cache history
cargo run -p cli -- backtest --strategy ratio_hop --from 2024-01-01 --to 2024-06-01
cargo run -p cli -- run --paper                  # paper vs testnet prices (default)
cargo run -p cli -- run --live --i-understand    # real orders, triple-gated
DATABASE_URL=sqlite://bot.db?mode=rwc sea-orm-cli migrate up   # apply migrations
cargo test && cargo clippy -- -D warnings && cargo fmt --check
```

## Configuration
Layered; each source overrides one above:
1. built-in defaults (code)
2. config file — `config/config.toml` (path override via `--config` or
   `BOT_CONFIG`); `config/config.example.toml` committed, documents every field
3. env vars, prefix `BOT_`, nest `__`
   (`BOT_EXCHANGE__NETWORK=demo`, `BOT_STRATEGY__NAME=ratio_hop`,
   `BOT_DB__URL=sqlite://bot.db`) — Docker/Heroku/CI path
4. CLI flags (`--paper`, `--live`, `--strategy`, …)

- Loader: `figment` — TOML provider + `Env::prefixed("BOT_").split("__")` —
  deserialized into one typed `Config` struct via serde with
  `#[serde(deny_unknown_fields)]` so typo errors, not silent default.
  (`config` crate alternative.)
- **Secrets are the exception to the file layer (invariant 6).** `api_key` /
  `api_secret` ONLY from env vars, never in TOML. Default names
  `BINANCE_API_KEY` / `BINANCE_API_SECRET` (eToro `ETORO_PUBLIC_KEY` /
  `ETORO_PRIVATE_KEY`); `exchange.key_env` / `secret_env` name others
  (`ExchangeSection::key_vars`, used by run, `config check`, audit;
  `fetch-data` keeps the defaults): several accounts (Binance
  sub-accounts) from one env. Names `[A-Z_][A-Z0-9_]*`, not `BOT_*` /
  `TRADEBOT_API_TOKEN`, not equal; MAX refuses them. Missing → hard
  error at startup. `exchange.rate_budget` (string, (0, 1], default 0.8)
  → `rate_limit::set_headroom` before any client: process-wide share of
  every venue's limits (Binance per IP, eToro per key, MAX); runs sharing
  an IP split it.
- `[engine] daily_loss`, `daily_loss_flatten`, `stale_after_bars` (see engine risk).
- `[limits] max_exposure`, `account_max` (positive strings; see engine risk); `[exchange]
  cancel_after_secs` (see Cancel-after).
- Money fields TOML strings (`fee = "0.001"`); bare number errors
  (invariant 1). Env same: `BOT_X='"0.001"'` until loader coerces.
- Validate on load, fail fast: whitelist non-empty, fee/slippage ≥ 0, live mode
  requires `exchange.network = "live"` + `--i-understand` gate. Bad config
  never reaches trading loop.
- Real config = `config/config.toml` or `config/*.local.toml` (both
  gitignored) or env; only `config.example.toml` and `config/examples/`
  committed (both loaded by tests, so they can't rot: every example loads,
  its strategy builds, file named after it, one per registered strategy →
  new strategy = add `config/examples/<name>.toml`). `exchange.network` defaults `testnet`. No field exists
  for a secret: `api_key` in a file = unknown-field error.
- `[log] level` (`run` only): `RUST_LOG`-syntax filter, validated on load;
  precedence `RUST_LOG` > config (`BOT_LOG__LEVEL` > file) > default
  `info,sqlx=warn`. `run` loads config before logging starts (loading
  logs nothing). backtest / fetch-data: `RUST_LOG` else `warn`.
  `[log] format` `text` (default) | `json` (console); `[log] file` = also
  append JSON lines (`cli::logging`: flat `timestamp`, `level`, `target`,
  `message`, fields — keys `deploy/alloy` parses) for a shipper; open
  failure = warning. Rotated by size (`logging::RotatingFile`, `[log]
  max_mb` 100 (0 = never), `keep` 5 ≥ 1): `<file>` → `<file>.1` .. `.keep`
  (not `*.jsonl`: shipper glob never re-reads), a line never split,
  rotation failure → stderr, writing goes on. Fatal run error also logged (`run stopped`). Engine
  order/cancel/fill lines log `Broker::client_order_id` (log only, never
  a decision): Binance `<run tag>-o-N`, paper the engine id.

## Definition of done (every change)
Not finished until all hold — per task, not at end:
- Compiles; `cargo clippy -- -D warnings` and `cargo fmt --check` pass.
- **Tests ship in the same change.** Unit tests for new logic; regression test
  if touching backtester P&L path or fill model. No test = not done.
  Assert against *expected* values derived independently —
  never mirror whatever code returns (passes
  vacuously, locks bugs). Fill model and `ratio_hop`:
  owner supplies or confirms expected numbers.
- **Docs in the same change.** Public items (traits, structs, `pub fn`) carry `///`
  comments stating intent, invariants, not restating signature. Stale docs
  = bug: update with code.
- Change alters architecture, invariant, or config field → update
  CLAUDE.md and `config.example.toml` same change.

## Commits
- One commit = one logical change. Feature, fix, refactor, rename
  separate commits even same session — never bundled.
- Commit as you go, not at end. Unit complete (code + test
  + docs, per Definition of done) → commit before next. This,
  not size rule, keeps diffs small.
- Mechanical apart from behavioral: formatting-only or rename
  commit never changes logic, so review stays on logic.
- Each commit builds, passes tests alone (don't break `git bisect`).
- Conventional Commit subject, imperative, ≤72 chars: `feat(storage): add trade_stats`.
  Body says why, not what diff shows.
- Never commit secrets, `*.local.toml`, `data/`. Never `--force` shared branch.
- Don't commit unless asked or task clearly calls. Change spans
  several logical units → propose split first, not one big commit.

## Conventions
- Errors: `thiserror` in libraries, `anyhow` in binary. No `unwrap()` outside
  tests.
- Async `tokio`; JSON `serde`; money `rust_decimal`; logs `tracing` (structured,
  no money values at info level). Levels: error = run stops / a person must
  act; warn = degraded, or an order/decision refused or dropped (rare, worth
  reading); info = the operator's timeline (start/stop, orders, fills,
  cancels, session changes, recoveries: a few per instrument per day);
  debug = per poll / value / request. Never per bar or per poll at info/warn:
  a repeating failure warns once (`exchange::streak::FailureStreak`), debug
  while it lasts, info on recovery with the count. One log line per event
  (feed and engine don't both log a session change).
- Metrics via `metrics` facade (`engine::metrics`, `exchange::metrics` name
  consts; no recorder = no-op, backtest clean). Bounded labels only (no ids,
  amounts). Metric `f64` = display/alerting only, never read back into a
  decision or books. No money values from the facade.
  Execution metrics (engine, every venue; paper = fill model's): `tradebot_fill_slippage_bps` {venue, side,
  kind market|stop}: market fill vs last close at decision (includes close→next open), stop-market vs its stop,
  + = worse for trader (`Run::tracked`); limits unmeasured. `tradebot_order_ack_seconds` {venue} = wall time of
  an accepted `Broker::submit`; fill latency not measured (= bar interval). Both bucketed (`SLIPPAGE_BUCKETS`,
  `ACK_BUCKETS`) + gauge `tradebot_assumed_slippage_bps` {venue}. `tradebot_reconcile_mismatch_total` {venue,
  kind balance|position|orphan|adopted|outside_close}. Alerts `SlippageAboveAssumed`, `OrderAckSlow`,
  `BooksVenueMismatch` (promtool 3.5.0 passes). `cli::telemetry::register_alerted_counters` registers alerted
  counters at 0 on exporter start (kill switch, daily loss, rate limited, fills recovered, mismatch per venue ×
  `MISMATCH_KINDS`); any-rise alerts = `increase(x[w]) > 0 or (x > 0 unless x offset w)`; a trip that ends the
  process before a scrape → TradeBotDown + log line is the record.
  `run` exports via `[metrics]` (`cli::telemetry`): off by default, loopback
  unless `allow_public`, money gauges (position qty, cost basis, realized
  P&L) only with `include_money`; exporter failure = warning, never stops
  trading. `[api] dashboard` (needs enabled): `api` serves `dashboard.html` (embedded) at
  `/` (+ `api::app` manifest/icons: installable), outside the token layer (page holds no data; asks for the token on 401,
  sessionStorage), follows `/events` (SSE over the `watch` channel: status now + each
  snapshot, latest only, ends with the run; read via fetch so the token stays in the
  header), re-reads /trades /orders when fills/working orders change; dashboard chart draws `/overlays` lines (oscillators in 110 px panes) via `api/src/strategy-lines.js`
(`/strategy-lines.js`, outside the token layer, shared with `/chart`); `/chart` (api/src/chart.html, outside the
token layer) = full-window live view (instrument picker, chart types, legend, fills, orders + avg entry,
strategy lines + oscillator panes, side panel P&L / positions / orders / fills); lines from `/overlays`
(token) = `ApiState.overlay: Option<api::ChartOverlay>` over `CandleHistory`, registered by
`main::chart_overlay`: a SECOND strategy built from the run's name + params, only `overlay` /
`overlay_panes` called (pure in bars + params), never the engine's object; scripts draw none; value / P&L computed in
  the browser for display only, marked at the live bid (long) / ask (short) when a quote
  newer than the last bar is in, else last close. Quotes: `cli::quotes` poller beside the
  engine (run's `select!`, API on only, every `QUOTE_POLL` 10 s, first after one period,
  failure = keep last + warn once, change only) → `watch` → `ApiState.quotes` → `/quotes`
  + SSE event `quotes` (apart from `status`); never a `MarketEvent` (strategy can't see
  it). Sources: eToro (`EtoroProvider::quotes`, rates, 6/min); others none yet. Deep
  walkthrough: doc/architecture.md "Dashboard". `[api]` same rules: off, loopback default, non-loopback needs
  `allow_public` + token in `TRADEBOT_API_TOKEN` (not `BOT_*`: that prefix is
  config layer), live view via observer `watch` channel, bind failure =
  warning. API stays read-only; future controls only pause/cancel/stop.
- Every strategy and fill model get unit tests. Backtester gets
  known-input regression test so refactor can't silently change P&L.
- Honest claims: number not measured (backtest return, latency) →
  label unverified. Mirrors owner's first-principles preference.

## Crates
`tokio, async-trait, inventory, rhai (optional), anthropic (research), reqwest, tokio-tungstenite, serde/serde_json,
rust_decimal, sea-orm, sea-orm-migration, figment, thiserror, anyhow, tracing, clap, toml,
metrics, metrics-exporter-prometheus, metrics-process, axum`.
(`barter-rs` option if later prefer ready-made framework over
hand-rolled traits; `rhai`/`wasmtime` when strategy scripting needed.)