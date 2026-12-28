"""Pre-FOMC drift on eToro SPY 1h bars, outside the engine, with a placebo.

Research script behind site/results.json "pre-fomc-drift-spy", not a
strategy. For every scheduled FOMC statement A in params.toml it takes the
return from the open of the bar starting at A - hours_before to the open of
the bar starting at A - lead_minutes (the engine's fills under
pre_fomc.rhai: market orders fill at the next bar's open). Events whose two
bars aren't both in the cache at exactly those times are skipped and
counted. It prints the per-event mean, t-statistic and hit rate, per
subperiod, and compares them with the same window on every other Tuesday to
Thursday (the placebo days: 14:00 New York taken as a pretend announcement)
and with DRAWS random sets of placebo days as many as the events.

Usage: python3 -I research/fomc/placebo.py DATA_DIR [SLIPPAGE_BPS]
  DATA_DIR      the bot's data directory (klines/etoro/SPY-1h.jsonl)
  SLIPPAGE_BPS  charged on entry and exit, as the backtest (default 1)
Returns are floats: a statistic, never money.
"""

import json
import math
import random
import statistics
import sys
import tomllib
from datetime import date, datetime, time, timedelta, timezone
from pathlib import Path
from zoneinfo import ZoneInfo

NY = ZoneInfo("America/New_York")
FROM, TO = date(2019, 1, 1), date(2026, 12, 1)
DRAWS = 1000
SEED = 20261228
SPLITS = [(date(2019, 1, 1), date(2021, 12, 31)), (date(2022, 1, 1), date(2026, 12, 1))]


def load_opens(data_dir):
    opens = {}
    with open(Path(data_dir) / "klines/etoro/SPY-1h.jsonl") as f:
        for line in f:
            b = json.loads(line)
            opens[b["open_time"]] = float(b["open"])
    return opens


def ms(dt):
    return int(dt.timestamp() * 1000)


def window_return(opens, at_ms, before_h, lead_min):
    a, b = at_ms - before_h * 3_600_000, at_ms - lead_min * 60_000
    if a in opens and b in opens:
        return opens[b] / opens[a] - 1
    return None


def stats(rs):
    n = len(rs)
    mean = statistics.fmean(rs)
    sd = statistics.stdev(rs) if n > 1 else float("nan")
    t = mean / (sd / math.sqrt(n)) if n > 1 and sd > 0 else float("nan")
    hit = sum(r > 0 for r in rs) / n
    total = math.prod(1 + r for r in rs) - 1
    return n, mean, t, hit, total


def show(label, rs):
    if not rs:
        print(f"{label}: none")
        return
    n, mean, t, hit, total = stats(rs)
    print(f"{label}: n {n}, mean {mean * 1e4:+.1f} bps, t {t:+.2f}, "
          f"hit {hit:.0%}, compounded {total:+.2%}")


def main():
    data_dir = sys.argv[1]
    slip = float(sys.argv[2]) / 1e4 if len(sys.argv) > 2 else 0.0001
    p = tomllib.loads((Path(__file__).parent / "params.toml").read_text())
    before_h, lead_min = p["hours_before"], p["lead_minutes"]
    opens = load_opens(data_dir)
    cost = (1 - slip) / (1 + slip)  # bought slip above, sold slip below

    fomc_days, events, skipped = set(), [], 0
    for s in p["announcements"]:
        at = datetime.strptime(s, "%Y-%m-%dT%H:%MZ").replace(tzinfo=timezone.utc)
        day = at.astimezone(NY).date()
        fomc_days.add(day)
        if not FROM <= day < TO:
            continue
        r = window_return(opens, ms(at), before_h, lead_min)
        if r is None:
            skipped += 1
        else:
            events.append((day, r))
    gross = [r for _, r in events]
    net = [(1 + r) * cost - 1 for r in gross]
    print(f"window {FROM} .. {TO}, {before_h} h before to {lead_min} min before "
          f"14:00 New York; slippage {slip * 1e4:g} bps a side; "
          f"{skipped} events without both bars")
    show("FOMC gross", gross)
    show("FOMC net", net)
    for a, b in SPLITS:
        show(f"FOMC gross {a.year}-{b.year}", [r for d, r in events if a <= d <= b])

    placebo = []
    d = FROM
    while d < TO:
        if d.weekday() in (1, 2, 3) and d not in fomc_days:
            at = datetime.combine(d, time(14), NY)
            r = window_return(opens, ms(at), before_h, lead_min)
            if r is not None:
                placebo.append(r)
        d += timedelta(days=1)
    show("other Tue-Thu gross", placebo)

    n, fomc_mean = len(gross), statistics.fmean(gross)
    rng = random.Random(SEED)
    draws = [rng.sample(placebo, n) for _ in range(DRAWS)]
    means = sorted(statistics.fmean(x) for x in draws)
    totals = sorted(math.prod(1 + r for r in x) - 1 for x in draws)
    at_least = sum(m >= fomc_mean for m in means)
    q = lambda f: means[min(DRAWS - 1, int(f * DRAWS))] * 1e4
    print(f"placebo: {DRAWS} draws of {n} days, mean of the draw's mean "
          f"{statistics.fmean(means) * 1e4:+.1f} bps, 5% {q(0.05):+.1f}, "
          f"50% {q(0.5):+.1f}, 95% {q(0.95):+.1f}; "
          f"{at_least} of {DRAWS} at or above FOMC's {fomc_mean * 1e4:+.1f}")
    print(f"placebo compounded: 5% {totals[DRAWS // 20]:+.2%}, "
          f"50% {totals[DRAWS // 2]:+.2%}, 95% {totals[DRAWS - DRAWS // 20]:+.2%}")


if __name__ == "__main__":
    main()
