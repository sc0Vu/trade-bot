"""Fetch every Swap of one concentrated-liquidity WETH/USDC pool over UTC days.

Keyless public RPCs only. Uniswap v3 and Aerodrome Slipstream emit the same
event: Swap(sender, recipient, int256 amount0, int256 amount1,
uint160 sqrtPriceX96, uint128 liquidity, int24 tick), state AFTER the swap.

Public L1 nodes prune logs (~2-3 days kept on rpc.flashbots.net, less on
publicnode, 2026-12-26): mainnet days must be fetched soon after.

Usage: python3 -I fetch_dex_evm.py <pool-key> 2026-12-24 [more days]
Writes data/dex/<pool-key>-<day>.jsonl (one swap per line, with block timestamp)
and data/dex/<pool-key>-<day>-gas.json (receipt sample: fee paid per swap tx).
"""
import json
import os
import random
import sys
import time
from datetime import datetime, timezone

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I drops it
import common
from common import http, path, rpc

SWAP = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"

# usdc_is_token0: price orientation. fee() read at "latest" (public nodes refuse
# historical eth_call): Uniswap fees are fixed; Aerodrome Slipstream fees can change.
POOLS = {
    "eth-uni500": dict(rpc="https://rpc.flashbots.net",
                       pool="0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640", usdc_is_token0=True, span=1000, fee_ppm=500, gap=1.0,
                       ts_rpc="https://ethereum-rpc.publicnode.com"),
    "arb-uni500": dict(rpc="https://arb1.arbitrum.io/rpc",
                       pool="0xC6962004f452bE9203591991D15f6b388e09E8D0", usdc_is_token0=False, span=50000, fee_ppm=500),
    "base-uni3000": dict(rpc="https://base-rpc.publicnode.com",
                         pool="0x6c561b446416e1a00e8e93e221854d6ea4171372", usdc_is_token0=False, span=2000, fee_ppm=3000),
    "base-aero": dict(rpc="https://base-rpc.publicnode.com",
                      pool="0x4a7af46bc8abc00048c6c7920a1488daf568366c", usdc_is_token0=False, span=2000, fee_ppm=384),
}


def block_ts(url, n):
    return int(rpc(url, "eth_getBlockByNumber", [hex(n), False])["timestamp"], 16)


def block_at(url, ts, hi):
    """First block with timestamp >= ts (gallop back from head, then bisect:
    pruned nodes refuse very old headers)."""
    step = 1000
    lo = hi - step
    while block_ts(url, lo) >= ts:
        hi, step = lo, step * 2
        lo = max(1, lo - step)
    while lo < hi:
        mid = (lo + hi) // 2
        if block_ts(url, mid) < ts:
            lo = mid + 1
        else:
            hi = mid
    return lo


def batch_ts(url, blocks):
    out = {}
    blocks = sorted(blocks)
    for i in range(0, len(blocks), 20):
        chunk = blocks[i:i + 20]
        body = [{"jsonrpc": "2.0", "id": j, "method": "eth_getBlockByNumber", "params": [hex(b), False]}
                for j, b in enumerate(chunk)]
        r = http(url, body, min_gap=1.0, tries=9)
        if not isinstance(r, list):  # node without batch support: one by one
            for b in chunk:
                out[b] = block_ts(url, b)
            continue
        for x in r:
            out[chunk[x["id"]]] = int(x["result"]["timestamp"], 16)
    return out


def s256(word):
    v = int(word, 16)
    return v - (1 << 256) if v >= 1 << 255 else v


def logs(url, pool, a, b, span):
    out, cur = [], a
    while cur <= b:
        end = min(b, cur + span - 1)
        try:
            out += rpc(url, "eth_getLogs", [{"address": pool, "fromBlock": hex(cur), "toBlock": hex(end),
                                             "topics": [SWAP]}])
            cur = end + 1
        except RuntimeError as e:
            if span <= 10:
                raise
            span //= 2
            print("  shrinking span", span, str(e)[:80])
    return out


def fetch(key, day):
    cfg = POOLS[key]
    out = path("dex", f"{key}-{day}.jsonl")
    if os.path.exists(out):
        gas_sample(key, day, out)
        return out
    url, pool = cfg["rpc"], cfg["pool"]
    t0 = int(datetime.strptime(day, "%Y-%m-%d").replace(tzinfo=timezone.utc).timestamp())
    common.GAP[0] = cfg.get("gap", 0.35)
    rng_p = path("dex", f"{key}-{day}-range.json")
    if os.path.exists(rng_p):
        a, b = json.load(open(rng_p))
    else:
        head = int(rpc(url, "eth_blockNumber", []), 16)
        a, b = block_at(url, t0, head), block_at(url, t0 + 86400, head) - 1
        json.dump([a, b], open(rng_p, "w"))
    try:
        fee = int(rpc(url, "eth_call", [{"to": pool, "data": "0xddca3f43"}, "latest"]), 16)
    except Exception:  # some public nodes refuse eth_call (rpc.flashbots.net: 403)
        fee = cfg["fee_ppm"]
    print(key, day, "blocks", a, b, "fee", fee)
    raw_p = path("dex", f"{key}-{day}-raw.json")
    if os.path.exists(raw_p):
        raw = json.load(open(raw_p))
    else:
        raw = logs(url, pool, a, b, cfg["span"])
        json.dump(raw, open(raw_p, "w"))
    ts_p = path("dex", f"{key}-{day}-ts.json")
    if os.path.exists(ts_p):
        ts = {int(k): v for k, v in json.load(open(ts_p)).items()}
    else:
        ts = batch_ts(cfg.get("ts_rpc", url), {int(x["blockNumber"], 16) for x in raw} | {a, b})
        json.dump(ts, open(ts_p, "w"))
    with open(out, "w") as f:
        f.write(json.dumps({"meta": True, "pool": pool, "fee_ppm": fee, "first_block": a, "last_block": b,
                            "first_ts": ts[a], "last_ts": ts[b], "usdc_is_token0": cfg["usdc_is_token0"]}) + "\n")
        for x in raw:
            d = x["data"][2:]
            w = [d[i:i + 64] for i in range(0, len(d), 64)]
            bn = int(x["blockNumber"], 16)
            f.write(json.dumps({"b": bn, "ts": ts[bn], "li": int(x["logIndex"], 16), "tx": x["transactionHash"],
                                "a0": s256(w[0]), "a1": s256(w[1]), "sqrt": int(w[2], 16),
                                "L": int(w[3], 16), "tick": s256(w[4])}) + "\n")
    print(" swaps", len(raw))
    gas_sample(key, day, out)
    return out


def gas_sample(key, day, out):
    """What one swap transaction paid, all-in (gasUsed x effectiveGasPrice, plus
    the L1 data fee Base receipts carry as l1Fee). 60 random swap txs."""
    gp = path("dex", f"{key}-{day}-gas.json")
    if os.path.exists(gp):
        return
    cfg = POOLS[key]
    url = cfg.get("ts_rpc", cfg["rpc"])
    txs = sorted({json.loads(line).get("tx") for line in open(out)} - {None})
    gas = []
    for h in random.Random(7).sample(txs, min(60, len(txs))):
        r = rpc(url, "eth_getTransactionReceipt", [h])
        if not r or r["status"] != "0x1":
            continue
        wei = int(r["gasUsed"], 16) * int(r["effectiveGasPrice"], 16) + int(r.get("l1Fee") or "0x0", 16)
        gas.append({"tx": h, "gas": int(r["gasUsed"], 16), "wei": wei})
    json.dump(gas, open(gp, "w"))


if __name__ == "__main__":
    key = sys.argv[1]
    for day in sys.argv[2:]:
        t = time.time()
        print(fetch(key, day), f"{time.time() - t:.0f}s")
