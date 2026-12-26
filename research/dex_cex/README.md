# DEX ↔ CEX arbitrage: can this bot do it?

Research note, 2026-12-26. No keys, no wallets, no transactions: keyless public
data only (Binance data dumps + REST, public EVM RPCs, Solana public RPC,
GeckoTerminal, Hyperliquid `/info`). Every number below was measured by the
scripts in this folder unless it is labelled **unverified**.

**Verdict.** No variant is viable for a retail operator running one machine,
with no co-location and no block-builder relationship.

- **CEX-DEX spot.** The binding constraint is competition for the next block,
  measured as how long gaps persist. Retail fees are a second, lower wall.
  At Binance's regular 0.1% taker fee, almost no gap clears the cost, on any
  chain. With a top-tier fee of 0.01–0.02%, gaps do clear the cost, but they
  close within one block on Ethereum. On Arbitrum they close within one
  second. On Base, a residual remains. It is at most tens of dollars a day per
  $10k on a quiet day, before any competition. Specialised searchers already
  harvest it with 200 ms blocks and priority-gas spam.
- **Hyperliquid vs Binance perps.** The binding constraint is capital cost.
  Hyperliquid funding ran 2.3–3.5% APR above Binance on BTC and ETH, and the
  sign was steady (HL > BN on 73–84% of days). Holding the spread costs one
  round trip and nets 2.1% (BTC) and 3.3% (ETH) APR on notional. That needs
  margin on two venues, and the 3-month T-bill paid 4.28%. The price-basis
  trade never clears the taker cost.

## 1. First principles: cost and constraint per leg

| Leg | Cost / constraint | Value used | Source |
|---|---|---|---|
| DEX swap | LP fee | Uniswap v3 0.05% (ETH, Arb), 0.3% (Base); Aerodrome Slipstream **dynamic**: inferred per swap p10/p50/p90 = 0.026/0.038/0.063% (Base, 2026-12-25); Orca whirlpool 0.04% | on-chain (`infer_fee.py`, whirlpool account) |
| DEX swap | gas, all-in per swap tx (median / p90 of 60 sampled swaps, ETH = $1,575) | Ethereum $0.11 / $0.78; Arbitrum $0.005 / $0.016; Base $0.017 / $0.11 (incl. L1 data fee) | receipts (`fetch_dex_evm.py`) |
| DEX swap | price impact (in-range liquidity, no tick crossing) | $10k: Base Aerodrome 0.5 bp, Ethereum 1.7 bp, Arbitrum 2.9 bp, Base 0.3% 0.2 bp, Orca 0.95 bp | Swap-event L (`gaps.py`) |
| CEX hedge | taker fee | 0.1% regular (0.075% paying in BNB); top VIP tiers about 0.01–0.02% **unverified**; maker hedging = fee ~0 but fill not guaranteed | Binance schedule (repo default 0.1%) |
| CEX hedge | book impact (one snapshot) | ETHUSDT $100k 0.21 bp; ETHUSDC $100k 1.34 bp; SOLUSDT spread 1.67 bp (tick-bound at $60) | `cex_depth.py` |
| Latency | block time | Ethereum 12.1 s, Arbitrum 0.28–0.30 s, Base 0.200 s (measured from block ranges), Solana ~0.4 s slots | block headers |
| Latency | ordering | Ethereum: builder auction; whoever builds the next block takes the gap. Arbitrum: Timeboost express lane; 3 entities won 99.74% of ~494k auctions (Jan 2025–Apr 2026), used mainly for CEX-DEX arbitrage. Base: priority-fee ordering, spam > 50% of gas (Q1 2025) | [arXiv 2509.22143](https://arxiv.org/abs/2509.22143), [Flashbots](https://writings.flashbots.net/mev-and-the-limits-of-scaling), [arXiv 2604.00234](https://arxiv.org/abs/2604.00234) |
| Competition | who wins CEX-DEX on L1 | 19 searchers, 7.2M arbitrages, ~$233.8M (Aug 2023–Mar 2025); 3 searchers took ¾; profits tied to builder integration | [Wu, Sui, Thiery, Pai, arXiv 2507.13023](https://arxiv.org/abs/2507.13023) |
| Competition | volume share | > ¼ of top-5 Ethereum DEX volume is non-atomic arbitrage; 11 searchers did > 80% of it ($132B) | [Heimbach et al., arXiv 2401.01622](https://arxiv.org/abs/2401.01622) |
| Theory | why fast blocks shrink the prize | with fees, arbitrage profit scales by the share of blocks that offer a trade, and that share falls as blocks get faster | [Milionis, Moallemi, Roughgarden, arXiv 2305.14604](https://arxiv.org/abs/2305.14604) |
| L2 prior | rollup gaps | 0.5M+ unexploited opportunities; value 0.03–0.05% of volume on Arbitrum/Base/OP; persist 10–20 blocks (2024 data) | [Gogol et al., arXiv 2406.02172](https://arxiv.org/abs/2406.02172) |
| Inventory | both sides pre-funded | to trade size S both ways: about 2S on-chain (USDC + ETH) and 2S on Binance (USDT + ETH); ETH inventory needs a perp hedge (funding) or carries price risk | arithmetic |
| Rebalancing | withdrawal fee / bridge time | Binance withdraws ETH/USDC on Arbitrum and Base directly; fees and deposit confirmation counts **unverified** (signed endpoint, not read) | — |
| Stablecoin basis | USDC (pool) vs USDT (Binance) | USDCUSDT averaged 1.00043 on 2026-12-25 (range 1.00021–1.00064): a 2–6 bp drift, handled in every comparison | Binance 1s |
| Failure modes | DEX leg | reverted tx (you pay gas, get nothing; reverts ~12–14% of Arbitrum txs, 30% of timeboosted); hedge leg done but swap reverts → naked position. CEX leg: partial fill / `-2010`. Both: price moves between the legs | [arXiv 2509.22143](https://arxiv.org/abs/2509.22143), [arXiv 2506.01462](https://arxiv.org/abs/2506.01462) |

An arbitrage of size S pays only if:

|gap| > pool fee + CEX fee + gas/S + impact(S),

and the gap has to still be there when the transaction lands.

## 2. Measured: DEX vs Binance

Window: 2026-12-25 UTC on every chain, plus 2026-12-24 on Arbitrum. Christmas
was quiet, and arbitrage profit grows with volatility (LVR ∝ σ²), so these
figures understate a busy day. One day per chain is a small sample.

Method:

- **Pool price.** `sqrtPriceX96` after the last swap of each block, taken from
  every `Swap` event.
- **Binance price.** ETHUSDT 1s close divided by USDCUSDT 1s close.
- **Grid, Ethereum.** One point per block end.
- **Grid, L2s.** One point per second. This is the resolution of Binance 1s
  data, so persistence below one second, which is 3–5 L2 blocks, is not
  measured.
- **Profitable.** Defined with the cost formula above. The fee is the one
  inferred from the last swap.
- **Reachable.** The trade is still profitable one grid step later: the next
  block on L1, one second on L2. The dollar figure counts one trade per
  reachable episode and assumes **no competitor**, so it is an upper bound.

Pools:

- Ethereum: Uniswap v3 USDC/WETH 0.05%.
- Arbitrum: Uniswap v3 WETH/USDC 0.05%.
- Base: Aerodrome Slipstream WETH/USDC (highest volume, $65M/day) and
  Uniswap v3 WETH/USDC 0.3%.

| pool (swaps/day) | \|gap\| p50 / p99 / p99.9 bps | share of points with \|gap\| > pool fee | $10k, CEX 0.1%: reachable $/day | $10k, CEX 0.02% | $10k, CEX 0.01% | same, latency 2 |
|---|---|---|---|---|---|---|
| Ethereum 0.05% (6,583) | 3.2 / 7.6 / 23.3 | 13.9% of blocks | 0 (13 episodes, every one gone next block) | 1 | 13 | 0 |
| Arbitrum 0.05%, 12-25 (16,587) | 2.5 / 5.2 / 5.9 | 2.8% of seconds | 0 | 2 | 3 | 0 |
| Arbitrum 0.05%, 12-24 (21,003) | 2.5 / 5.2 / 6.3 | 3.0% | 0 | 0 | 0 | 0 |
| Base Aerodrome (23,641) | 2.0 / 7.3 / 15.2 | 6.0% | 11 | 114 | 160 | 6 / 22 (0.02 / 0.01%) |
| Base Uni 0.3% (4,621) | 9.9 / 29.1 / 31.5 | 0.4% | 3 | 33 | 94 | 3 / 27 |

The full grid covers $1k, $10k and $100k, fees 0.1%, 0.02% and 0.01%, and
latency 1 or 2. It is in `data/results/summary.md`, regenerated by
`summarize.py`.

How to read the table:

1. **The pools sit inside their fee band.** Arbitrum's 0.05% pool exceeded
   ±5 bp of Binance in only 3% of seconds, with p99.9 = 5.9 bp. The 0.3% Base
   pool stays inside ±30 bp: p99.9 is 31.5 bp. This is the signature of
   arbitrage that is already done, and done fast: the pool is pushed back to
   the edge of the no-trade band. The median |gap| at swap seconds (4.1 bp on
   Arbitrum) is larger than against Binance a few seconds earlier (2.3 bp).
   The pool moves only once the gap clears the arbitrageur's cost, so the pool
   trails Binance. That is stickiness, not clock error.
2. **Ethereum: a gap never survives a block** at 0.1% taker. The profitable
   episodes measured were all 1 block long, with zero reachable at any size.
   Whoever builds the next block takes the gap. Results 2401.01622 and
   2507.13023 describe exactly this: integrated searcher-builders.
3. **Arbitrum: zero to $3/day per $10k**, even with VIP fees, over two days.
   Gaps close within the second, and Timeboost sells the express lane to the
   winning searcher.
4. **Base is the only place a residual shows.** It is $11/day per $10k at
   0.1% taker with latency ≤ 1 s, and $0 at 2 s. With fees at 0.01–0.02%, it
   is up to $114–160/day, falling to $6–22 at 2 s. All figures assume nobody
   else takes the gap. Base blocks are 200 ms, so "reachable at 1 s" means the
   gap outlived 5 blocks while spam bots, the majority of gas, were bidding
   on it. Gogol et al. found the same kind of 10–20-block residuals in 2024,
   worth 0.03–0.05% of volume. The residual is either too small for the
   specialists, or a 1-second-resolution artefact (Binance's 1s close is the
   last trade). This study cannot tell those apart.
   **Unverified that a retail bot would win any of it.**
5. **$100k does not help.** Impact rises (2.9 bp at $10k on Arbitrum, about 10×
   that at $100k with no tick crossing assumed, which understates it) and
   episodes thin out. Gas is not the constraint on L2s: $0.005–0.017 per swap
   is under 0.2 bp of $10k.

### Solana (coarse)

Orca SOL/USDC whirlpool, fee 0.04%, $15M TVL. No keyless slot-level history
was found. The data is 727 trades over 29 minutes on 2026-12-26 (GeckoTerminal),
compared with Binance SOLUSDT/USDCUSDT 1s:

- Buys executed at a median of +1.6 bp vs Binance (p90 +5.8 bp).
- Sells executed at a median of −2.1 bp (p10 −6.3 bp).
- No trade beat Binance by more than the 0.1% taker fee.
- 2.5% of trades ($24k notional) beat it by more than 0.01%.
- 2026-12-25 minute closes vs Binance: |gap| p50 2.8 bp, p99 8.7 bp. This is
  an upper bound that includes timing noise.

Same band picture as the EVM pools. Persistence was not measured (it would
need slot-level data). Solana CEX-DEX is Jito-bundle territory, which is
**unverified** here.

## 3. Hyperliquid perp vs Binance USDⓈ-M perp

`hl_vs_binance.py`. Funding is daily sums of hourly HL funding and 8-hourly
(some 4-hourly) Binance funding, over 365 days to 2026-12-26.

Fees, published base tiers: HL taker 0.045% / maker 0.015%; Binance taker
0.05% / maker 0.02%. One round trip on both venues at taker = 0.19%.

| coin | HL APR | Binance APR | HL − BN | days HL > BN | short HL / long BN, held all year, after taker round trip | trailing-7-day switch rule (10% APR hurdle) |
|---|---|---|---|---|---|---|
| BTC | 5.79% | 3.48% | 2.31% | 73% | **2.12%** | never triggered |
| ETH | 5.87% | 2.37% | 3.49% | 80% | **3.30%** | −0.17% |
| SOL | 1.22% | 0.10% | 1.12% | 60% | 0.93% | −0.19% |
| XRP | 2.27% | 0.80% | 1.47% | 59% | 1.28% | −1.10% |
| DOGE | 5.44% | 3.27% | 2.16% | 66% | 1.97% | −0.60% |
| HYPE | 9.40% | 5.28% | 4.12% | 68% | 3.93% | −1.72% |

The last 180 days look the same: BTC 2.15%, ETH 3.19%. The spread is steady
(daily sd ~1–2 bp), so this is a carry, not an arbitrage. Rate-chasing loses
to fees.

APR is on notional. On capital it is lower: both legs need margin on separate
venues with no cross-margin, so each leg has its own liquidation price. At 2x
per leg, capital ≈ notional, so ETH earns ~3.3% on capital. The 3-month
T-bill (`data/macro/tbill_3m.csv`, 2026-12-17) paid 4.28%.

Leverage changes the picture only by adding risk. At 5x per leg the return is
~8% on capital, but a ~20% move liquidates one leg unless margin is moved
across venues in time. That means a Binance withdrawal plus the Hyperliquid
bridge: minutes, and fees **unverified**. Stablecoin basis adds noise: HL
margin is USDC, Binance margin is USDT.

Price basis (HL/BN − 1, 1m closes, last 3 days):

- |basis| p50 is 1–3 bp and p99 is 4.5–14 bp.
- Deviations from the 3-day mean exceeded the 19 bp taker round trip in at
  most 0.02% of minutes, on XRP and DOGE.
- At the maker round trip (7 bp) the share is 0.1–2% of minutes, and 8.5% on
  DOGE. Those are last-trade closes: bid/ask bounce is included and maker
  fills are not guaranteed. **Unverified** as a strategy.

## 4. Verdict per variant

| Variant | Measured outcome | Binding constraint | What would have to be true |
|---|---|---|---|
| Ethereum L1 CEX-DEX | 0 reachable at any size or fee; gaps close in 1 block | builder auction: the next block's builder or searcher takes it | own builder, or exclusive order flow to one (2507.13023); CEX fee near 0; sub-second Binance feed in co-location |
| Arbitrum CEX-DEX | $0–3/day per $10k | Timeboost express lane (3 entities, 99.74%) and sub-second closure | buy the express lane (it costs more than the residual measured); VIP or maker CEX fees |
| Base CEX-DEX | $11/day per $10k at 0.1% taker, ≤ $160 at 0.01%, uncompeted, quiet day; ~0 at 2 s latency | latency and spam competition at 200 ms blocks; retail CEX fee | sub-second loop near the sequencer; maker/VIP fees; winning priority-fee auctions against spam bots. Not shown possible here |
| Solana CEX-DEX | pools trade within ±2 bp of Binance; 0 trades beat the 0.1% fee | same band; Jito bundle competition (**unverified**) | slot-level data to measure first |
| HL vs Binance funding carry | +2.1% (BTC) / +3.3% (ETH) APR on notional, 365 d | capital cost (T-bill 4.28%) plus two-venue margin and liquidation risk | leverage with automatic cross-venue margin moves (new liquidation risk), or a rate regime where the spread widens |
| HL vs Binance price basis | taker: never; maker: a few % of minutes, unfillable as measured | fees vs a 1–3 bp basis | maker on both venues with queue priority |

**What this means for the bot.** Do not build a DEX venue for arbitrage. One
small, honest note could go in results: the HL−BN funding carry and its
comparison with T-bills. It would follow the repo's existing `funding_carry`
"no edge" record, and adding it is the owner's call.

## Files

| File | What it does |
|---|---|
| `common.py` | polite HTTP/JSON-RPC (spacing, backoff), cache paths, percentiles |
| `fetch_cex.py` | Binance spot 1s klines from daily dumps (ETHUSDT, USDCUSDT, SOLUSDT) |
| `fetch_dex_evm.py` | every Swap of one pool per UTC day from keyless RPCs, exact block timestamps (batched), a 60-receipt gas sample |
| `infer_fee.py` | fee each swap actually paid, from consecutive Swap events (validated: Uniswap pools return exactly 500 / 3000 ppm) |
| `gaps.py` | gap distribution, profitable share, episodes, reachable $/day per size, CEX fee and latency |
| `summarize.py` | markdown table of every `gaps.py` run → `data/results/summary.md` |
| `cex_depth.py` | Binance book snapshot impact at $1k / $10k / $100k |
| `solana_orca.py` | Orca whirlpool state (Solana RPC), recent trades (GeckoTerminal), comparison with Binance |
| `hl_vs_binance.py` | funding spread + static and switching carry after fees; 1m price basis |
| `run_all.sh` | reproduces everything (mainnet logs are pruned by public nodes after ~2–3 days: rerun with recent days) |

Data lives in `data/` (gitignored). Endpoints used:

- `data.binance.vision`, `data-api.binance.vision`, `fapi.binance.com`
- `rpc.flashbots.net` (Ethereum logs), `ethereum-rpc.publicnode.com` (headers,
  receipts), `arb1.arbitrum.io/rpc`, `base-rpc.publicnode.com`
- `api.mainnet-beta.solana.com`, `api.geckoterminal.com`,
  `api.hyperliquid.xyz/info`

`mainnet.base.org` answered 429 immediately, and `eth.llamarpc.com` answered
525. No API tokens were read.

## Limitations

- One quiet day per chain (Christmas); two days on Arbitrum.
- Base and Ethereum were not measured on 2026-12-24: Ethereum public nodes
  had already pruned it.
- Binance 1s closes are last trades, so there is no sub-second persistence on
  L2s.
- Impact assumes no tick crossing.
- Gas is what ordinary swaps paid, not competitive searcher bids, so it
  understates the cost of winning.
- Aerodrome's fee at a given moment is approximated by the last swap's fee.
- The Solana sample is 29 minutes.
- Withdrawal and bridge fees were not read (signed endpoint).
