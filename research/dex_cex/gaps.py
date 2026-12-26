"""DEX pool price vs Binance, per second: gap distribution, profitable share
after costs at $1k/$10k/$100k, and how long profitable gaps last.

Usage: python3 -I gaps.py <pool-key> <day> [cex_taker=0.001] [latency=1]

Grid: L1 (blocks > 1.5 s) = one point per block end, latency in blocks
(1 = the gap must survive the next block: whoever builds it could have taken it);
L2 = one point per second (Binance 1s resolution), latency in seconds.

Prices: pool state after the last swap of each block (Swap event sqrtPriceX96),
carried forward until the next swap; Binance ETHUSDT 1s close / USDCUSDT 1s close
(the pool is USDC-quoted, Binance USDT-quoted). Gap = DEX / CEX - 1.

Cost of one arbitrage of size S (fraction of S):
    pool fee (inferred from the last swap, ``infer_fee``) + CEX taker fee + gas/S + pool price impact(S)
impact from the in-range liquidity L the Swap event reports (no tick crossing:
an approximation that understates impact for $100k when liquidity is thin
just past the current tick). CEX-side impact taken as 0 (Binance ETHUSDT book
is deep; unverified at $100k). Gas = median all-in fee of 60 sampled swap txs
in the pool that day (what a normal swap paid, not what a competing searcher
bids: understates competitive cost).

Episode = run of consecutive grid points where the trade at size S is profitable.
"Reachable" = the episode is still profitable ``latency`` points after it
opened (a retail bot has to see Binance, sign, send and get included).
"""
import bisect
import json
import os
import sys
from statistics import median

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I drops it
from common import DATA, pct, path
from infer_fee import infer

Q96 = 2 ** 96
SIZES = [1_000, 10_000, 100_000]


def load_cex(day):
    def rd(sym):
        return {int(t): float(c) for t, c in (line.split(",") for line in open(
            os.path.join(DATA, "binance", f"{sym}-1s-{day}.csv")))}
    eth, usdc = rd("ETHUSDT"), rd("USDCUSDT")
    out, last_u = {}, 1.0
    for t in sorted(eth):
        last_u = usdc.get(t, last_u)
        out[t] = eth[t] / last_u
    return out


def load_dex(key, day):
    lines = open(os.path.join(DATA, "dex", f"{key}-{day}.jsonl")).read().splitlines()
    meta = json.loads(lines[0])
    swaps = [json.loads(x) for x in lines[1:]]
    swaps.sort(key=lambda x: (x["b"], x["li"]))
    t0 = meta["usdc_is_token0"]
    per_sec = {}  # second -> (price, L, sqrt) after the last swap stamped that second
    for x in swaps:
        s = x["sqrt"] / Q96
        p = 1e12 / (s * s) if t0 else s * s * 1e12
        per_sec[x["ts"]] = (p, x["L"], s)
    gas = json.load(open(os.path.join(DATA, "dex", f"{key}-{day}-gas.json")))
    gas_eth = median(g["wei"] for g in gas) / 1e18
    blocks = meta["last_block"] - meta["first_block"] + 1
    block_s = (meta["last_ts"] - meta["first_ts"] + 1) / blocks
    return meta, swaps, per_sec, gas_eth, block_s


def impact(size, L, s, usdc_t0):
    raw = size * 1e6
    return raw * s / L if usdc_t0 else raw / (L * s)


def main():
    key, day = sys.argv[1], sys.argv[2]
    cex_fee = float(sys.argv[3]) if len(sys.argv) > 3 else 0.001
    lat = int(sys.argv[4]) if len(sys.argv) > 4 else 1
    cex = load_cex(day)
    meta, swaps, per_sec, gas_eth, block_s = load_dex(key, day)
    fee = meta["fee_ppm"] / 1e6
    # fee actually charged: inferred per swap (dynamic on Aerodrome), last one known at t
    inferred = sorted((t, f) for t, f, _ in infer(key, day))
    inf_t = [t for t, _ in inferred]

    def fee_at(t):
        i = bisect.bisect_right(inf_t, t) - 1
        return inferred[i][1] if i >= 0 else fee
    fee = median(f for _, f in inferred) if inferred else fee
    secs = sorted(cex)
    eth_px = median(cex.values())
    gas_usd = gas_eth * eth_px

    # alignment check: which CEX lag makes the gap smallest (block stamps are whole seconds).
    # A minimum at a negative lag is expected even with exact clocks: arbitrageurs move the
    # pool only once the gap clears their cost, so the pool trails Binance (sticky, not slow clock).
    swap_secs = sorted(per_sec)
    lag_med = {}
    for lag in (-6, -4, -3, -2, -1, 0, 1, 2):
        v = sorted(abs(per_sec[t][0] / cex[t + lag] - 1) for t in swap_secs if t + lag in cex)
        lag_med[lag] = pct(v, .5)

    gaps = []
    if block_s > 1.5:
        # slow blocks (L1): one point per block end, CEX at the block's timestamp
        # (blocks without swaps: timestamp interpolated between swap blocks)
        known = sorted({x["b"]: x["ts"] for x in swaps}.items())
        kb = [b for b, _ in known]
        last_by_block = {}
        for x in swaps:
            s_ = x["sqrt"] / Q96
            last_by_block[x["b"]] = (1e12 / (s_ * s_) if meta["usdc_is_token0"] else s_ * s_ * 1e12, x["L"], s_)
        state = None
        for b in range(kb[0], kb[-1] + 1):
            state = last_by_block.get(b, state)
            i = bisect.bisect_left(kb, b)
            if kb[i] == b:
                t = known[i][1]
            else:
                (b0, t0_), (b1, t1_) = known[i - 1], known[i]
                t = round(t0_ + (t1_ - t0_) * (b - b0) / (b1 - b0))
            if t in cex:
                gaps.append((t, state[0] / cex[t] - 1, state[1], state[2]))
        unit = "block"
    else:
        # fast blocks (L2): one point per second, DEX state after the last swap stamped <= t
        state = None
        for t in secs:
            if t in per_sec:
                state = per_sec[t]
            if state is None:
                continue
            gaps.append((t, state[0] / cex[t] - 1, state[1], state[2]))
        unit = "s"
    absg = sorted(abs(g) for _, g, _, _ in gaps)
    res = {"key": key, "day": day, "unit": unit, "pool_fee": fee, "cex_fee": cex_fee, "latency_s": lat,
           "swaps": len(swaps), "seconds": len(gaps), "block_s": block_s, "gas_eth": gas_eth,
           "gas_usd": gas_usd, "eth_usdc": eth_px, "lag_median_abs_gap_bps": {k: v * 1e4 for k, v in lag_med.items()},
           "abs_gap_bps": {q: pct(absg, q) * 1e4 for q in (.5, .9, .99, .999)},
           "share_gt_pool_fee": sum(abs(g) > fee_at(t) for t, g, _, _ in gaps) / len(gaps),
           "median_L_impact_bps_10k": median(impact(1e4, L, s, meta["usdc_is_token0"]) for _, _, L, s in gaps) * 1e4,
           "sizes": {}}
    for S in SIZES:
        prof = []
        for t, g, L, s in gaps:
            cost = fee_at(t) + cex_fee + gas_usd / S + impact(S, L, s, meta["usdc_is_token0"])
            prof.append((t, (abs(g) - cost) * S))
        # episodes over consecutive seconds
        eps, cur = [], None
        for i, (t, p) in enumerate(prof):
            if p > 0:
                if cur and i == cur["end"] + 1:
                    cur["end"] = i
                    cur["path"].append(p)
                else:
                    cur = {"start": i, "end": i, "path": [p]}
                    eps.append(cur)
            else:
                cur = None
        durs = sorted(len(e["path"]) for e in eps)
        reach = [e for e in eps if len(e["path"]) > lat]
        res["sizes"][S] = {
            "share_profitable": sum(p > 0 for _, p in prof) / len(prof),
            "episodes": len(eps),
            "dur_p50": pct(durs, .5) if durs else 0, "dur_p90": pct(durs, .9) if durs else 0,
            "dur_max": durs[-1] if durs else 0,
            "reachable_episodes": len(reach),
            # one trade per reachable episode, at the profit still there after the latency
            "reachable_usd_day": sum(e["path"][lat] for e in reach),
            "best_case_usd_day": sum(max(e["path"]) for e in eps),
        }
    json.dump(res, open(path("results", f"gaps-{key}-{day}-fee{cex_fee}-lat{lat}.json"), "w"), indent=1)
    print(f"{key} {day}: {len(swaps)} swaps, block {block_s:.3f} s, pool fee (median inferred) {fee:.4%}, CEX taker {cex_fee:.3%}, "
          f"gas/swap {gas_eth:.2e} ETH = ${gas_usd:.3f} (ETH ${eth_px:.0f}), latency {lat} {unit}(s)")
    print("  median |gap| bps by CEX lag:", {k: round(v * 1e4, 2) for k, v in lag_med.items()})
    print("  |gap| bps p50/p90/p99/p99.9:", {q: round(v, 2) for q, v in res["abs_gap_bps"].items()},
          f" share > pool fee: {res['share_gt_pool_fee']:.2%}; impact $10k at median L: "
          f"{res['median_L_impact_bps_10k']:.2f} bps")
    for S, r in res["sizes"].items():
        print(f"  ${S:>7,}: profitable {r['share_profitable']:.3%} of {unit}s, episodes {r['episodes']}, "
              f"len p50/p90/max {r['dur_p50']}/{r['dur_p90']}/{r['dur_max']} {unit}s, reachable {r['reachable_episodes']}"
              f" -> ${r['reachable_usd_day']:.2f}/day (best case ${r['best_case_usd_day']:.2f})")


if __name__ == "__main__":
    main()
