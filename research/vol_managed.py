"""Moreira & Muir's volatility-managed SPY, outside the engine.

Research script behind site/results.json "vol-managed-spy", not a strategy.
The paper's portfolio, monthly: weight = c / (last month's realized
variance), uncapped, so calm months are held with leverage. The engine can't
trade that on eToro: vol_target caps the weight at 1 on spot, and leveraged
CFDs pay overnight fees the backtester doesn't model. This script shows what
the leverage would add, priced at the cheapest plausible financing: the
3-month bill rate on whatever is borrowed (weight > 1) and earned on what is
not invested (weight < 1). Real margin loans cost more, so the leveraged
rows are an upper bound.

c is set so the managed returns' volatility equals SPY's over the whole
window: that uses the whole sample (as the paper does) and only scales the
returns, so Sharpe ratios don't depend on it; capped rows apply the cap
after scaling.

Usage: python3 -I research/vol_managed.py DATA_DIR
  DATA_DIR  the bot's data directory (klines/etoro/SPY-1d.jsonl, macro/tbill_3m.csv)
Daily closes of eToro's SPY (prices only: dividends left out of every row
alike). Floats: statistics, never money.
"""

import bisect
import csv
import json
import math
import statistics
import sys
from datetime import date, datetime, timezone
from pathlib import Path
from zoneinfo import ZoneInfo

NY = ZoneInfo("America/New_York")
FROM, TO = date(2019, 1, 1), date(2026, 12, 1)
DAYS = 252  # trading days a year, to annualize


def load(data_dir):
    bars = []
    with open(Path(data_dir) / "klines/etoro/SPY-1d.jsonl") as f:
        for line in f:
            b = json.loads(line)
            d = datetime.fromtimestamp(b["close_time"] / 1000, timezone.utc).astimezone(NY).date()
            bars.append((d, float(b["close"])))
    rates = []
    with open(Path(data_dir) / "macro/tbill_3m.csv") as f:
        for row in csv.DictReader(f):
            if row["value"] not in ("", "."):
                rates.append((date.fromisoformat(row["date"]), float(row["value"]) / 100))
    return bars, rates


def rate_on(rates, d):
    i = bisect.bisect_right(rates, (d, math.inf)) - 1
    return rates[i][1] if i >= 0 else 0.0


def summary(label, rs, rf):
    eq, peak, dd = 1.0, 1.0, 0.0
    for r in rs:
        eq *= 1 + r
        peak = max(peak, eq)
        dd = max(dd, 1 - eq / peak)
    years = len(rs) / DAYS
    ex = [r - f for r, f in zip(rs, rf)]
    sharpe = statistics.fmean(ex) / statistics.stdev(ex) * math.sqrt(DAYS)
    vol = statistics.stdev(rs) * math.sqrt(DAYS)
    print(f"{label}: total {eq - 1:+.2%}, CAGR {eq ** (1 / years) - 1:+.1%}, "
          f"vol {vol:.1%}, max dd {dd:.1%}, Sharpe (excess) {sharpe:.2f}")


def main():
    bars, rates = load(sys.argv[1])
    days, rets, rf, month = [], [], [], []
    for (d0, c0), (d1, c1) in zip(bars, bars[1:]):
        if FROM <= d1 < TO:
            days.append(d1)
            rets.append(c1 / c0 - 1)
            rf.append(rate_on(rates, d0) * (d1 - d0).days / 365)
            month.append((d1.year, d1.month))
    # realized variance per calendar month, applied to the next month
    rv = {}
    for m, r in zip(month, rets):
        rv[m] = rv.get(m, 0.0) + r * r
    prev = {}
    keys = sorted(rv)
    for a, b in zip(keys, keys[1:]):
        prev[b] = rv[a]
    keep = [i for i, m in enumerate(month) if m in prev]  # first month: no prior variance
    rets = [rets[i] for i in keep]
    rf = [rf[i] for i in keep]
    raw_w = [1 / prev[month[i]] for i in keep]

    def managed(scale, cap):
        out, ws = [], []
        for r, f, w in zip(rets, rf, raw_w):
            w = min(w * scale, cap)
            ws.append(w)
            out.append(w * r + (1 - w) * f)  # borrow / lend the rest at the bill rate
        return out, ws

    unmanaged_vol = statistics.stdev(rets)
    lo, hi = 0.0, 1.0
    while statistics.stdev(managed(hi, math.inf)[0]) < unmanaged_vol:
        hi *= 2
    for _ in range(100):  # bisection on c: managed vol = SPY's
        mid = (lo + hi) / 2
        if statistics.stdev(managed(mid, math.inf)[0]) < unmanaged_vol:
            lo = mid
        else:
            hi = mid
    c = (lo + hi) / 2
    print(f"{days[keep[0]]} .. {days[keep[-1]]}, {len(rets)} days; c scaled to SPY's vol")
    summary("SPY held", rets, rf)
    for cap in (math.inf, 2.0, 1.0):
        rs, ws = managed(c, cap)
        name = "uncapped" if cap == math.inf else f"cap {cap:g}"
        summary(f"managed {name} (mean weight {statistics.fmean(ws):.2f}, "
                f"max {max(ws):.2f})", rs, rf)


if __name__ == "__main__":
    main()
