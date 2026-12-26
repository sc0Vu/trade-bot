"""funding_spread on a point-in-time universe, outside the engine.

Research script behind site/results.json "funding-spread-24-perps" (its
survivorship check), not a strategy. The engine result trades 24 perps that
still trade today; this picks the universe as it looked on 2022-01-01: the 40
USDⓈ-M USDT perpetuals with the most quote volume in December 2021 among
those listed before it, delisted ones included as far as Binance still
serves them (`SETTLING`; symbols Binance removed or reused, such as the old
LUNA, are missing). Then the strategy's rule, simplified: weekly or daily,
short the k with the highest funding summed over the window, long the k
lowest, capital/(2k) each at the close, resized beyond 20%; marks at 4h
closes, funding at each settlement, a coin without bars for 48 h closed at
its last close; fee + slippage per traded notional; no margin, no
liquidation (the engine has both). Prints every combination for the whole
universe and for its survivors only.

    python3 research/funding_spread_pit.py fetch <dir>    # keyless, ~10 min
    python3 research/funding_spread_pit.py run <dir> 2022-01-01 2026-11-20
"""

import bisect
import json
import math
import os
import statistics as st
import sys
import time
import urllib.request
from datetime import datetime, timezone

HOST = "https://fapi.binance.com"
HOUR = 3_600_000
DEC_2021, JAN_2022 = 1638316800000, 1640995200000
END = 1795392000000  # 2026-11-20


def get(path):
    for i in range(5):
        try:
            with urllib.request.urlopen(HOST + path, timeout=20) as r:
                return json.load(r)
        except OSError:
            time.sleep(2 * (i + 1))
    raise SystemExit(f"failed: {path}")


def fetch(out, n=40):
    os.makedirs(out, exist_ok=True)
    info = get("/fapi/v1/exchangeInfo")
    json.dump(info, open(f"{out}/exchangeInfo.json", "w"))
    listed = [
        s["symbol"]
        for s in info["symbols"]
        if s["contractType"] == "PERPETUAL"
        and s["quoteAsset"] == "USDT"
        and s["onboardDate"] < DEC_2021
        and s["status"] in ("TRADING", "SETTLING")
    ]
    volume = {}
    for s in listed:
        k = get(f"/fapi/v1/klines?symbol={s}&interval=1d&startTime={DEC_2021}&endTime={JAN_2022 - 1}&limit=40")
        volume[s] = sum(float(x[7]) for x in k)
    top = sorted(volume, key=volume.get, reverse=True)[:n]
    json.dump({"top": top, "vol": volume}, open(f"{out}/universe.json", "w"))
    for s in top:
        bars, t = [], DEC_2021
        while t < END:
            k = get(f"/fapi/v1/klines?symbol={s}&interval=4h&startTime={t}&limit=1500")
            bars += k
            if len(k) < 1500:
                break
            t = k[-1][0] + 1
        rates, t = [], DEC_2021
        while t < END:
            f = get(f"/fapi/v1/fundingRate?symbol={s}&startTime={t}&limit=1000")
            rates += f
            if len(f) < 1000:
                break
            t = f[-1]["fundingTime"] + 1
        json.dump(bars, open(f"{out}/{s}.k.json", "w"))
        json.dump(rates, open(f"{out}/{s}.f.json", "w"))
        print(s, len(bars), len(rates), flush=True)


def ms(day):
    return int(datetime.fromisoformat(day).replace(tzinfo=timezone.utc).timestamp() * 1000)


def run(d, start, end, survivors_only):
    info = json.load(open(f"{d}/exchangeInfo.json"))
    status = {s["symbol"]: s["status"] for s in info["symbols"]}
    uni = json.load(open(f"{d}/universe.json"))["top"]
    if survivors_only:
        uni = [s for s in uni if status.get(s) == "TRADING"]
    closes, fts, fcum = {}, {}, {}
    for s in uni:
        closes[s] = {x[6] + 1: float(x[4]) for x in json.load(open(f"{d}/{s}.k.json"))}
        rates = json.load(open(f"{d}/{s}.f.json"))
        fts[s] = [x["fundingTime"] for x in rates]
        cum = [0.0]
        for x in rates:
            cum.append(cum[-1] + float(x["fundingRate"]))
        fcum[s] = cum
    times = sorted(t for t in closes["BTCUSDT"] if ms(start) <= t <= ms(end))

    def window(s, a, b):
        i, j = bisect.bisect_right(fts[s], a), bisect.bisect_right(fts[s], b)
        return fcum[s][j] - fcum[s][i], j > i

    def sim(hours, k, every, cost=0.0007):
        pos, px, seen, eq, curve, carry, last = {}, {}, {}, 1.0, [], 0.0, None
        for t in times:
            for s in list(pos):
                if t in closes[s]:
                    eq += pos[s] * (closes[s][t] - px[s])
                    px[s], seen[s] = closes[s][t], t
                if last is not None:
                    paid = -pos[s] * px[s] * window(s, last, t)[0]
                    eq, carry = eq + paid, carry + paid
                if t - seen[s] > 48 * HOUR:
                    eq -= abs(pos[s]) * px[s] * cost
                    del pos[s]
            if (t // HOUR) % every == 0:
                sig = {}
                for s in uni:
                    if t in closes[s]:
                        v, any_rate = window(s, t - hours * HOUR, t)
                        if any_rate:
                            sig[s] = v
                ranked = sorted(sig, key=sig.get)
                n = min(k, len(ranked) // 2)
                longs, shorts = set(ranked[:n]), set(ranked[len(ranked) - n:])
                for s in set(sig) | {p for p in pos if t in closes[p]}:
                    p = closes[s][t]
                    target = (1 / (2 * k) / p) * (1 if s in longs else -1 if s in shorts else 0)
                    cur = pos.get(s, 0.0)
                    delta = target - cur
                    flip = cur and target and (target > 0) != (cur > 0)
                    if delta and (abs(delta * p) > 0.2 / (2 * k) or not target or not cur or flip):
                        eq -= abs(delta) * p * cost
                        if target:
                            pos[s], px[s], seen[s] = target, p, t
                        else:
                            pos.pop(s, None)
            curve.append(eq)
            last = t
        rets = [curve[i] / curve[i - 1] - 1 for i in range(1, len(curve)) if curve[i - 1] > 0]
        sharpe = st.mean(rets) / st.stdev(rets) * math.sqrt(6 * 365)
        peak, dd = 0.0, 0.0
        for e in curve:
            peak = max(peak, e)
            dd = max(dd, 1 - e / peak)
        return eq, carry, sharpe, dd

    print(("survivors" if survivors_only else "all"), len(uni), "coins:", " ".join(s[:-4] for s in uni))
    for hours in (72, 168, 504):
        for k in (2, 3, 5):
            for every in (24, 168):
                eq, carry, sharpe, dd = sim(hours, k, every)
                print(
                    f"window {hours:3} h  k {k}  every {every:3} h  final {eq:6.3f}"
                    f"  funding {carry:+.3f}  sharpe {sharpe:+.2f}  max drawdown {dd:.0%}"
                )


if __name__ == "__main__":
    if sys.argv[1] == "fetch":
        fetch(sys.argv[2])
    else:
        run(sys.argv[2], sys.argv[3], sys.argv[4], False)
        run(sys.argv[2], sys.argv[3], sys.argv[4], True)
