"""Orca SOL/USDC whirlpool vs Binance SOLUSDT (coarse: no slot-level history).

Keyless: GeckoTerminal public API (last 300 trades per call; minute OHLCV),
Solana public RPC (whirlpool account: fee rate, liquidity, sqrt price),
Binance 1s klines (data-api.binance.vision REST, daily dumps).

Usage:
  python3 -I solana_orca.py collect [rounds=6] [every_s=300]   # poll recent trades
  python3 -I solana_orca.py analyze [day=2026-12-25]

Trade price = USDC amount / SOL amount. A small trade's price sits a pool fee
off the mid (sells below, buys above) plus its own impact, so per trade the
"effective gap" vs Binance is what that trader got: a gap > pool fee + CEX fee
on the far side of a trade means an arbitrageur could have done better.
"""
import base64
import json
import os
import struct
import sys
import time
from datetime import datetime, timezone

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I drops it
from common import DATA, http, path, pct

POOL = "Czfq3xZZDmsdGdUyrNLtRhGc47cXcZtLG4crryfu44zE"
GT = "https://api.geckoterminal.com/api/v2/networks/solana/pools/" + POOL
SOL_RPC = "https://api.mainnet-beta.solana.com"
SOL_MINT = "So11111111111111111111111111111111111111112"


def whirlpool():
    """Whirlpool account layout: 8 discriminator, 32 config, 1 bump, u16 tick_spacing,
    2 seed, u16 fee_rate (1e-6), u16 protocol_fee_rate, u128 liquidity, u128 sqrt_price (Q64.64)."""
    r = http(SOL_RPC, {"jsonrpc": "2.0", "id": 1, "method": "getAccountInfo",
                       "params": [POOL, {"encoding": "base64"}]}, min_gap=1.0)
    raw = base64.b64decode(r["result"]["value"]["data"][0])
    fee_rate = struct.unpack_from("<H", raw, 45)[0]
    liq = int.from_bytes(raw[49:65], "little")
    sqrt = int.from_bytes(raw[65:81], "little") / 2 ** 64
    price = sqrt * sqrt * 1e9 / 1e6  # SOL 9 dp, USDC 6 dp
    return {"fee": fee_rate / 1e6, "liquidity": liq, "sqrt": sqrt, "price": price, "at": int(time.time())}


def collect(rounds, every):
    p = path("sol", "trades.jsonl")
    seen = set()
    if os.path.exists(p):
        seen = {json.loads(x)["tx"] for x in open(p)}
    wp = whirlpool()
    json.dump(wp, open(path("sol", "whirlpool.json"), "w"))
    print("whirlpool", wp)
    for i in range(rounds):
        d = http(GT + "/trades", min_gap=3.0)["data"]
        n = 0
        with open(p, "a") as f:
            for x in d:
                a = x["attributes"]
                if a["tx_hash"] in seen or a.get("is_anomalous"):
                    continue
                seen.add(a["tx_hash"])
                sol_in = a["from_token_address"] == SOL_MINT
                sol = float(a["from_token_amount"] if sol_in else a["to_token_amount"])
                usdc = float(a["to_token_amount"] if sol_in else a["from_token_amount"])
                ts = int(datetime.strptime(a["block_timestamp"], "%Y-%m-%dT%H:%M:%SZ")
                         .replace(tzinfo=timezone.utc).timestamp())
                f.write(json.dumps({"tx": a["tx_hash"], "ts": ts, "slot": a["block_number"],
                                    "side": "sell" if sol_in else "buy", "sol": sol, "usdc": usdc}) + "\n")
                n += 1
        print(f"round {i + 1}: {n} new trades")
        if i + 1 < rounds:
            time.sleep(every)


def binance_1s(sym, start, end):
    out, cur = {}, start
    while cur <= end:
        r = http(f"https://data-api.binance.vision/api/v3/klines?symbol={sym}&interval=1s"
                 f"&startTime={cur * 1000}&endTime={end * 1000}&limit=1000")
        if not r:
            break
        for k in r:
            out[k[0] // 1000] = float(k[4])
        cur = r[-1][0] // 1000 + 1
    return out


def analyze(day):
    wp = json.load(open(path("sol", "whirlpool.json")))
    fee = wp["fee"]
    trades = [json.loads(x) for x in open(path("sol", "trades.jsonl"))]
    trades = [t for t in trades if t["sol"] > 0 and t["usdc"] > 0]
    start, end = min(t["ts"] for t in trades), max(t["ts"] for t in trades)
    cex = {}
    for sym in ("SOLUSDT", "USDCUSDT"):
        cp = path("sol", f"binance-{sym}-1s-{start}-{end}.json")
        if not os.path.exists(cp):
            json.dump(binance_1s(sym, start - 2, end + 2), open(cp, "w"))
        cex[sym] = {int(k): v for k, v in json.load(open(cp)).items()}
    usdc_last, ref = 1.0, {}
    for t in sorted(cex["SOLUSDT"]):
        usdc_last = cex["USDCUSDT"].get(t, usdc_last)
        ref[t] = cex["SOLUSDT"][t] / usdc_last  # SOL in USDC
    rows = [(t, (t["usdc"] / t["sol"]) / ref[t["ts"]] - 1) for t in trades if t["ts"] in ref]
    print(f"Orca SOL/USDC fee {fee:.4%} (whirlpool account); {len(rows)} trades "
          f"{datetime.fromtimestamp(start, timezone.utc):%Y-%m-%d %H:%M}..{datetime.fromtimestamp(end, timezone.utc):%H:%M} UTC")
    for side in ("buy", "sell"):
        g = sorted(x for t, x in rows if t["side"] == side)
        if g:
            print(f"  {side:4} trade price vs Binance (USDC) bps p10/p50/p90: "
                  f"{[round(pct(g, q) * 1e4, 2) for q in (.1, .5, .9)]} (n={len(g)})")
    # a trade that bought SOL below / sold above Binance by more than a CEX fee was an
    # arbitrage leg someone could hedge at a profit (sides as GeckoTerminal labels them)
    for cf in (0.001, 0.0001):
        hit = [t for t, x in rows if (t["side"] == "buy" and x < -cf) or (t["side"] == "sell" and x > cf)]
        usd = sum(t["usdc"] for t in hit)
        print(f"  trades beating Binance by > CEX fee {cf:.2%}: {len(hit)} ({len(hit) / len(rows):.1%}), ${usd:,.0f}")
    # $10k impact from in-range liquidity (Q64.64 sqrt of raw price): d(sqrt) = dy_raw / L
    dy = 1e4 * 1e6
    print(f"  $10k impact at snapshot liquidity: {dy / (wp['liquidity'] * wp['sqrt']) * 1e4:.2f} bps "
          f"(no tick crossing)")
    # coarse full day: GeckoTerminal minute closes vs Binance 1s close at the minute's end
    mp = path("sol", f"gt-minute-{day}.json")
    t0 = int(datetime.strptime(day, "%Y-%m-%d").replace(tzinfo=timezone.utc).timestamp())
    if not os.path.exists(mp):
        bars, before = [], t0 + 86400
        while before > t0:
            r = http(GT + f"/ohlcv/minute?aggregate=1&limit=1000&currency=token&before_timestamp={before}",
                     min_gap=3.0)["data"]["attributes"]["ohlcv_list"]
            if not r:
                break
            bars += r
            before = min(b[0] for b in r)
        json.dump(bars, open(mp, "w"))
    bars = {b[0]: b[4] for b in json.load(open(mp)) if t0 <= b[0] < t0 + 86400}
    dayf = os.path.join(DATA, "binance", f"SOLUSDT-1s-{day}.csv")
    if os.path.exists(dayf):
        c = {int(a): float(b) for a, b in (x.split(",") for x in open(dayf))}
        u = {int(a): float(b) for a, b in (x.split(",") for x in open(dayf.replace("SOLUSDT", "USDCUSDT")))}
        c = {t: v / u.get(t, 1.0) for t, v in c.items()}  # SOL in USDC
        mg = sorted(abs(bars[m] / c[m + 59] - 1) for m in bars if m + 59 in c)
        print(f"  {day} minute closes ({len(mg)}): |gap| bps p50/p90/p99 "
              f"{[round(pct(mg, q) * 1e4, 2) for q in (.5, .9, .99)]} (last trade in the minute vs Binance "
              f"at second 59: timing noise included, an upper bound)")


if __name__ == "__main__":
    if sys.argv[1] == "collect":
        collect(int(sys.argv[2]) if len(sys.argv) > 2 else 6, int(sys.argv[3]) if len(sys.argv) > 3 else 300)
    else:
        analyze(sys.argv[2] if len(sys.argv) > 2 else "2026-12-25")
