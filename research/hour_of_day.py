"""Hour-of-day and weekday returns of BTCUSDT on Binance, from cached 1h bars.

Research script behind site/results.json "hour-of-day-btc", not a strategy.
Asks whether any hour or weekday earns enough to pay for trading in and out
of it: prints each hour's mean open-to-close return (bps) with its t-stat,
each weekday's mean per day, and the in-sample "hold only the positive
hours" gross return per year next to what that schedule's round trips cost.

    trade-bot fetch-data --symbol BTCUSDT --interval 1h --from 2024-01-01
    python3 research/hour_of_day.py [data dir] [fee per side] [slippage bps]
"""

import json
import math
import statistics as st
import sys
from datetime import datetime, timezone

data = sys.argv[1] if len(sys.argv) > 1 else "data"
fee = float(sys.argv[2]) if len(sys.argv) > 2 else 0.001
slip = float(sys.argv[3]) / 1e4 if len(sys.argv) > 3 else 0.0005

by_hour = {h: [] for h in range(24)}
by_day = {d: [] for d in range(7)}
bars = 0
with open(f"{data}/klines/binance/BTCUSDT-1h.jsonl") as f:
    for line in f:
        r = json.loads(line)
        t = datetime.fromtimestamp(r["open_time"] / 1000, timezone.utc)
        x = math.log(float(r["close"]) / float(r["open"]))
        by_hour[t.hour].append(x)
        by_day[t.weekday()].append(x)
        bars += 1
years = bars / 8760
print(f"{bars} bars, {years:.2f} years")
for h, v in by_hour.items():
    m = st.mean(v)
    t = m / (st.stdev(v) / math.sqrt(len(v)))
    print(f"{h:02}:00 UTC  mean {m * 1e4:+6.2f} bps  t {t:+5.2f}")
for d, v in by_day.items():
    print(f"weekday {d} (0 = Monday)  {st.mean(v) * 24 * 1e4:+6.1f} bps a day")
good = [h for h, v in by_hour.items() if st.mean(v) > 0]
gross = sum(sum(by_hour[h]) for h in good) / years
# One entry and one exit per contiguous block of chosen hours per day.
blocks = sum(1 for h in good if (h - 1) % 24 not in good)
cost = blocks * 365 * 2 * (fee + slip)
print(f"positive hours {good}: gross {gross:+.1%} a year (picked in sample)")
print(f"{blocks} blocks a day: round trips cost {cost:.0%} a year at {fee:.2%} + {slip * 1e4:.0f} bps a side")
# The best single block (one round trip a day), also picked in sample.
best = max(
    ((s, n) for s in range(24) for n in range(1, 13)),
    key=lambda b: sum(st.mean(by_hour[(b[0] + i) % 24]) for i in range(b[1])),
)
edge = sum(st.mean(by_hour[(best[0] + i) % 24]) for i in range(best[1]))
print(
    f"best block {best[0]:02}:00 for {best[1]} h: {edge * 1e4:+.1f} bps a day gross,"
    f" {edge * 365:+.1%} a year; one round trip a day costs {365 * 2 * (fee + slip):.0%}"
)
# Over the whole span: holding, the best block before costs, and after one
# round trip a day (log returns summed, costs as log(1 - rate) per side).
days = bars / 24
hold = math.exp(sum(sum(v) for v in by_hour.values())) - 1
block_log = sum(sum(by_hour[(best[0] + i) % 24]) for i in range(best[1]))
net_log = block_log + 2 * days * math.log(1 - fee - slip)
print(
    f"whole span: hold {hold:+.1%}; best block {math.exp(block_log) - 1:+.1%} before costs,"
    f" {math.exp(net_log) - 1:+.1%} after"
)
