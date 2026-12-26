"""Infer the swap fee each swap actually paid, from consecutive Swap events.

Between two swaps with the same in-range liquidity L (no tick crossed, no
mint/burn in between: L equal is the check), the pool's net input is fixed by
the price move: token1 in -> L*(s1 - s0), token0 in -> L*(1/s1 - 1/s0), with s =
sqrtPriceX96 / 2^96. fee = 1 - net / gross (gross = the event's positive amount).
Needed because Aerodrome Slipstream fees are dynamic and public nodes refuse
historical eth_call. Checked on the fixed-fee Uniswap pools (must give their tier).

Usage: python3 -I infer_fee.py <pool-key> <day>
"""
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I drops it
from common import DATA, path, pct

Q96 = 2 ** 96


def infer(key, day):
    lines = open(os.path.join(DATA, "dex", f"{key}-{day}.jsonl")).read().splitlines()
    sw = sorted((json.loads(x) for x in lines[1:]), key=lambda x: (x["b"], x["li"]))
    fees = []  # (ts, fee)
    for a, b in zip(sw, sw[1:]):
        if a["L"] != b["L"] or a["sqrt"] == b["sqrt"]:
            continue
        s0, s1 = a["sqrt"] / Q96, b["sqrt"] / Q96
        if b["a1"] > 0 and s1 > s0:
            net, gross = b["L"] * (s1 - s0), b["a1"]
        elif b["a0"] > 0 and s1 < s0:
            net, gross = b["L"] * (1 / s1 - 1 / s0), b["a0"]
        else:
            continue
        if gross > 0 and gross * 1e-9 < net <= gross * 1.000001:  # skip dust / rounding noise
            fees.append((b["ts"], 1 - net / gross, gross))
    return fees


if __name__ == "__main__":
    key, day = sys.argv[1], sys.argv[2]
    f = infer(key, day)
    big = sorted(x[1] for x in f if x[2] > (1e8 if "aero" in key or "uni" in key else 0))
    allf = sorted(x[1] for x in f)
    print(f"{key} {day}: {len(f)} swaps usable; fee p10/p50/p90 (all) "
          f"{[round(pct(allf, q) * 1e6) for q in (.1, .5, .9)]} ppm; amount-filtered n={len(big)} "
          f"{[round(pct(big, q) * 1e6) for q in (.1, .5, .9)]} ppm")
    json.dump([[t, v] for t, v, _ in f], open(path("results", f"fees-{key}-{day}.json"), "w"))
