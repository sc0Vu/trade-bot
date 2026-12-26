"""Hyperliquid perp vs Binance USD-M perp: funding spread and price basis.

Keyless: Hyperliquid POST /info (fundingHistory, candleSnapshot), Binance
fapi /fundingRate and /klines. Caches raw answers under data/hl/.

Usage: python3 -I hl_vs_binance.py [days_funding=180] [days_basis=3]

Fees (published base tiers, read 2026-12-26; unverified for any given account):
Hyperliquid taker 0.045% / maker 0.015%; Binance USD-M taker 0.05% / maker 0.02%.
"""
import json
import os
import sys
import time
from statistics import mean, pstdev

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I drops it
from common import http, path, pct

COINS = ["BTC", "ETH", "SOL", "XRP", "DOGE", "HYPE"]
HL = "https://api.hyperliquid.xyz/info"
FAPI = "https://fapi.binance.com/fapi/v1"
FEES = {"taker": 0.00045 + 0.0005, "maker": 0.00015 + 0.0002}  # one fill on each venue
DAY = 86_400_000


def cached(name, fn):
    p = path("hl", name)
    if os.path.exists(p):
        return json.load(open(p))
    v = fn()
    json.dump(v, open(p, "w"))
    return v


def hl_funding(coin, start, end):
    out, cur = [], start
    while cur < end:
        r = http(HL, {"type": "fundingHistory", "coin": coin, "startTime": cur, "endTime": end}, min_gap=0.5)
        if not r:
            break
        out += r
        nxt = r[-1]["time"] + 1
        if nxt <= cur:
            break
        cur = nxt
    return out


def bn_funding(sym, start, end):
    out, cur = [], start
    while cur < end:
        r = http(f"{FAPI}/fundingRate?symbol={sym}&startTime={cur}&endTime={end}&limit=1000")
        if not r:
            break
        out += r
        cur = r[-1]["fundingTime"] + 1
        if len(r) < 1000:
            break
    return out


def hl_candles(coin, start, end):
    out, cur = [], start
    while cur < end:
        r = http(HL, {"type": "candleSnapshot", "req": {"coin": coin, "interval": "1m", "startTime": cur,
                                                        "endTime": end}}, min_gap=0.5)
        if not r:
            break
        out += [[c["t"], c["c"]] for c in r]
        cur = r[-1]["t"] + 60_000
    return out


def bn_candles(sym, start, end):
    out, cur = [], start
    while cur < end:
        r = http(f"{FAPI}/klines?symbol={sym}&interval=1m&startTime={cur}&endTime={end}&limit=1500")
        if not r:
            break
        out += [[k[0], k[4]] for k in r]
        cur = r[-1][0] + 60_000
    return out


def funding_study(coin, fh, fb, start):
    # daily sums of funding rate (fraction of notional paid by longs)
    days = {}
    for x in fh:
        d = (x["time"] - start) // DAY
        days.setdefault(d, [0.0, 0.0])[0] += float(x["fundingRate"])
    for x in fb:
        d = (x["fundingTime"] - start) // DAY
        if d in days:
            days[d][1] += float(x["fundingRate"])
    ks = sorted(k for k in days if k >= 0)[:-1]  # drop the partial last day
    hl = [days[k][0] for k in ks]
    bn = [days[k][1] for k in ks]
    diff = [h - b for h, b in zip(hl, bn)]
    res = {"coin": coin, "days": len(ks), "hl_apr": mean(hl) * 365, "bn_apr": mean(bn) * 365,
           "diff_apr": mean(diff) * 365, "diff_sd_daily": pstdev(diff), "pos_days": sum(d > 0 for d in diff) / len(diff)}
    # no-lookahead rule: sign of trailing 7-day mean spread decides the side for day k
    # (+1 = short HL / long Binance, i.e. collect HL - BN); enter only if trailing APR beats fee hurdle
    # static: short HL / long Binance the whole window, one open + one close per venue
    for kind, rt in FEES.items():
        res[f"static_{kind}_apr"] = (sum(diff) - 2 * rt) / len(diff) * 365
    for kind, rt in FEES.items():
        pnl, pos, trades = 0.0, 0, 0
        for i in range(7, len(diff)):
            trail = mean(diff[i - 7:i]) * 365
            want = 0
            if abs(trail) > 0.10:  # 10% APR hurdle, arbitrary, fixed in advance
                want = 1 if trail > 0 else -1
            if want != pos:
                # closing costs a round trip's half on each venue, opening the other half
                legs = (1 if pos else 0) + (1 if want else 0)
                pnl -= legs * rt
                trades += legs
                pos = want
            pnl += pos * diff[i]
        n = len(diff) - 7
        res[f"rule_{kind}_apr"] = pnl / n * 365
        res[f"rule_{kind}_fills"] = trades
    return res


def basis_study(coin, ch, cb):
    b = dict((t, float(c)) for t, c in cb)
    pairs = [(t, float(c) / b[t] - 1) for t, c in ch if t in b]
    xs = [p for _, p in pairs]
    s = sorted(abs(x) for x in xs)
    m = mean(xs)
    # lag-1 autocorrelation of basis deviations (persistence per minute)
    d = [x - m for x in xs]
    ac = sum(d[i] * d[i - 1] for i in range(1, len(d))) / sum(v * v for v in d)
    # deviations from the window mean: what a convergence trade could harvest
    dev = sorted(abs(x - m) for x in xs)
    return {"coin": coin, "minutes": len(xs), "mean_bps": m * 1e4, "abs_p50_bps": pct(s, .5) * 1e4,
            "abs_p99_bps": pct(s, .99) * 1e4, "dev_p99_bps": pct(dev, .99) * 1e4,
            "dev_max_bps": dev[-1] * 1e4, "ac1": ac,
            "share_dev_gt_taker_rt": sum(v > 2 * FEES["taker"] for v in dev) / len(dev),
            "share_dev_gt_maker_rt": sum(v > 2 * FEES["maker"] for v in dev) / len(dev)}


def main():
    days_f = int(sys.argv[1]) if len(sys.argv) > 1 else 180
    days_b = int(sys.argv[2]) if len(sys.argv) > 2 else 3
    end = int(time.time() // 86400 * 86400 * 1000)  # today 00:00 UTC
    fs, bs = [], []
    for c in COINS:
        sym = c + "USDT"
        st = end - days_f * DAY
        fh = cached(f"hl-funding-{c}-{st}-{end}.json", lambda: hl_funding(c, st, end))
        fb = cached(f"bn-funding-{c}-{st}-{end}.json", lambda: bn_funding(sym, st, end))
        if fh and fb:
            fs.append(funding_study(c, fh, fb, st))
        sb = end - days_b * DAY
        ch = cached(f"hl-1m-{c}-{sb}-{end}.json", lambda: hl_candles(c, sb, end))
        cb = cached(f"bn-1m-{c}-{sb}-{end}.json", lambda: bn_candles(sym, sb, end))
        if ch and cb:
            bs.append(basis_study(c, ch, cb))
    out = {"window_end": end, "days_funding": days_f, "days_basis": days_b, "funding": fs, "basis": bs}
    json.dump(out, open(path("hl", "summary.json"), "w"), indent=1)
    print(f"funding, {days_f} d to {time.strftime('%Y-%m-%d', time.gmtime(end / 1000))} (APR = daily mean x 365)")
    print("coin  days   HL_apr   BN_apr  diff_apr  sd_day_bp  HL>BN  static_tkr  rule_taker  rule_maker  fills")
    for r in fs:
        print(f"{r['coin']:5} {r['days']:4} {r['hl_apr']:8.2%} {r['bn_apr']:8.2%} {r['diff_apr']:8.2%} "
              f"{r['diff_sd_daily'] * 1e4:9.2f} {r['pos_days']:6.0%} {r['static_taker_apr']:10.2%} {r['rule_taker_apr']:10.2%} "
              f"{r['rule_maker_apr']:10.2%} {r['rule_taker_fills']:6}")
    print(f"\nbasis HL/BN - 1, 1m closes, last {days_b} d")
    print("coin   min  mean_bp  |b|p50  |b|p99  dev_p99  dev_max  ac1   >taker_rt  >maker_rt")
    for r in bs:
        print(f"{r['coin']:5} {r['minutes']:5} {r['mean_bps']:7.2f} {r['abs_p50_bps']:7.2f} {r['abs_p99_bps']:7.2f} "
              f"{r['dev_p99_bps']:7.2f} {r['dev_max_bps']:8.2f} {r['ac1']:5.2f} {r['share_dev_gt_taker_rt']:9.3%} "
              f"{r['share_dev_gt_maker_rt']:9.3%}")


if __name__ == "__main__":
    main()
