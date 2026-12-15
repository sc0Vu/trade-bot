"""Hold the Nasdaq Composite unless VIX / VIX3M is above a threshold.

Research script behind site/results.json "vix-term-nasdaq". Outside the
engine (no fill model): close to close on the cached daily index, each
reading taken as known 2 days after its day (as the backtest's rule), 5 bps
per switch. Floats are fine here: display-only statistics, never orders.

    trade-bot fetch-macro          # vix, vix3m, nasdaq into data/macro/
    python3 research/vix_term_nasdaq.py [data_dir]
"""
import bisect
import datetime as dt
import math
import sys

DATA = sys.argv[1] if len(sys.argv) > 1 else "data"
COST = 0.0005


def load(key):
    out = {}
    with open(f"{DATA}/macro/{key}.csv") as f:
        next(f)
        for line in f:
            day, value = line.strip().split(",")[:2]
            out[day] = float(value)
    return out


vix, vix3m, nasdaq = load("vix"), load("vix3m"), load("nasdaq")
ratio_days = sorted(d for d in vix if d in vix3m)


def known_ratio(day):
    """Newest VIX / VIX3M whose day is at least 2 days before `day`."""
    limit = (dt.date.fromisoformat(day) - dt.timedelta(days=2)).isoformat()
    i = bisect.bisect_right(ratio_days, limit) - 1
    return vix[ratio_days[i]] / vix3m[ratio_days[i]] if i >= 0 else None


def run(threshold, start, end):
    days = sorted(d for d in nasdaq if start <= d < end)
    equity, peak, drawdown, returns, held, switches = 1.0, 1.0, 0.0, [], None, 0
    for a, b in zip(days, days[1:]):
        r = known_ratio(a)
        want = threshold is None or (r is not None and r <= threshold)
        if want != held:
            if held is not None:
                equity *= 1 - COST
                switches += 1
            held = want
        step = nasdaq[b] / nasdaq[a] - 1 if held else 0.0
        equity *= 1 + step
        returns.append(step)
        peak = max(peak, equity)
        drawdown = max(drawdown, 1 - equity / peak)
    mean = sum(returns) / len(returns)
    sd = (sum((x - mean) ** 2 for x in returns) / (len(returns) - 1)) ** 0.5
    return equity - 1, drawdown, mean / sd * math.sqrt(252), switches


for start, end in [("2009-10-01", "2018-01-01"), ("2018-01-01", "2026-12-01")]:
    print(f"{start} to {end}")
    for threshold in (None, 0.9, 1.0, 1.05, 1.1, 1.2):
        ret, dd, sharpe, switches = run(threshold, start, end)
        name = "hold" if threshold is None else f"<= {threshold}"
        print(f"  {name:>7}  return {100 * ret:+7.1f}%  drawdown {100 * dd:5.1f}%"
              f"  Sharpe {sharpe:.2f}  switches {switches}")
