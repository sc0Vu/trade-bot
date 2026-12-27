"""Do Binance USDⓈ-M positioning metrics predict the next day's or week's return?

Research script behind site/results.json "oi-positioning-perps", not a
strategy. Standard library only (floats: statistics, not money).

    python3 -I research/oi_positioning/fetch.py research/oi_positioning/data 2021-12-01 2026-12-26 BTCUSDT ETHUSDT SOLUSDT BNBUSDT XRPUSDT DOGEUSDT
    trade-bot fetch-data --venue binance-usdm --symbol BTCUSDT,ETHUSDT,SOLUSDT,BNBUSDT,XRPUSDT,DOGEUSDT --interval 4h --from 2021-06-01
    python3 -I research/oi_positioning/analyze.py research/oi_positioning/data data [fee per side] [slippage bps]

Point in time: a decision at day D 00:00 UTC reads only metrics rows
stamped at or before D 00:00 − 10 minutes (Binance serves the same 5-minute
rows over REST within minutes of their stamp; the 10 minutes is the
margin) and the 4h close at D 00:00. Forward returns run from that close
to the close 1 or 7 days later (log, per coin).

Features (per coin, at D):
  oi_1d     ln(open interest now / 24 h earlier)
  oi_7d     ln(open interest now / 7 days earlier)
  oi_x_px   oi_1d · sign(the coin's last-day return): + = open interest
            growing with the move (new positions chasing it)
  top_pos   top traders' long/short position ratio, z-score vs its
            last 30 daily readings
  top_acc   top traders' long/short account ratio, same z-score
  crowd     all accounts' long/short ratio, same z-score
  taker     ln(mean taker buy/sell volume ratio over the last 24 h), z-score
            vs its last 30 daily values

Statistics, in sample (2022–2024) and out of sample (2025 – Nov 2026):
  ts_ic     per coin, Spearman correlation of feature with the forward
            return, averaged over the coins; t = mean of the coins'
            ic·√(n/h) (overlapping h-day windows counted once per h)
  xs_ic     per day, Spearman correlation across the coins, mean and
            t = mean / sd · √(days / h)
Then the trade every surviving sign implies: per coin long when the
feature's z is on the side the in-sample ts_ic favours, short otherwise,
rebalanced daily (h = 1) or weekly (h = 7), equal weight, at the given
cost per side (fee + slippage) on every change: mean yearly return gross
and net next to holding the same coins, with the rule's mean position
(+1 always long, −1 always short) and t(net) = the equal-weight book's
mean net period return / its sd · √periods: a rule short on average looks good in a
falling market whatever it predicts. Funding is left out (a few % a
year either way: small next to what costs take from a daily flip).
"""

import csv
import glob
import json
import math
import os
import statistics as st
import sys
from datetime import datetime, timedelta, timezone

meta, kl = sys.argv[1], sys.argv[2]
fee = float(sys.argv[3]) if len(sys.argv) > 3 else 0.0005
slip = float(sys.argv[4]) / 1e4 if len(sys.argv) > 4 else 0.0005
cost = fee + slip
SYMS = sorted(os.path.basename(p) for p in glob.glob(os.path.join(meta, "*USDT")))
SPLIT = datetime(2025, 1, 1, tzinfo=timezone.utc)
START = datetime(2022, 1, 1, tzinfo=timezone.utc)
END = datetime(2026, 11, 30, tzinfo=timezone.utc)
MARGIN = timedelta(minutes=10)
DAY = timedelta(days=1)
FEATURES = ["oi_1d", "oi_7d", "oi_x_px", "top_pos", "top_acc", "crowd", "taker"]


def ts(s):
    return datetime.strptime(s, "%Y-%m-%d %H:%M:%S").replace(tzinfo=timezone.utc)


def num(s):
    try:
        x = float(s)
    except ValueError:
        return None
    return x if math.isfinite(x) and x > 0 else None


def load_metrics(sym):
    """5-minute rows sorted by time: (t, oi, top_acc, top_pos, crowd, taker)."""
    rows = []
    for path in sorted(glob.glob(os.path.join(meta, sym, f"{sym}-metrics-*.csv"))):
        with open(path) as f:
            for r in csv.DictReader(f):
                try:
                    t = ts(r["create_time"])
                except (KeyError, ValueError):
                    continue
                rows.append((t, num(r["sum_open_interest"]),
                             num(r["count_toptrader_long_short_ratio"]),
                             num(r["sum_toptrader_long_short_ratio"]),
                             num(r["count_long_short_ratio"]),
                             num(r["sum_taker_long_short_vol_ratio"])))
    rows.sort(key=lambda x: x[0])
    return rows


def load_closes(sym):
    """4h close by close time (rounded up to the bar boundary)."""
    out = {}
    with open(os.path.join(kl, "klines", "binance-usdm", f"{sym}-4h.jsonl")) as f:
        for line in f:
            r = json.loads(line)
            t = datetime.fromtimestamp((r["close_time"] + 1) / 1000, timezone.utc)
            out[t] = float(r["close"])
    return out


def last_at(rows, idx, t, col):
    """Newest non-empty value of `col` stamped ≤ t, scanning back from idx."""
    i = idx
    while i >= 0 and rows[i][0] > t:
        i -= 1
    while i >= 0:
        if rows[i][col] is not None:
            return rows[i][col], i
        i -= 1
    return None, -1


def daily_features(sym):
    rows = load_metrics(sym)
    closes = load_closes(sym)
    times = [r[0] for r in rows]
    import bisect
    out = {}
    hist = {"top_pos": [], "top_acc": [], "crowd": [], "taker": []}
    d = START - timedelta(days=40)
    while d <= END:
        cut = d - MARGIN
        i = bisect.bisect_right(times, cut) - 1
        if i < 0 or (cut - rows[i][0]) > timedelta(hours=2):
            d += DAY
            continue
        f = {}
        oi, _ = last_at(rows, i, cut, 1)
        oi1, _ = last_at(rows, i, cut - DAY, 1)
        oi7, _ = last_at(rows, i, cut - 7 * DAY, 1)
        px, px1 = closes.get(d), closes.get(d - DAY)
        if oi and oi1:
            f["oi_1d"] = math.log(oi / oi1)
            if px and px1 and px != px1:
                f["oi_x_px"] = f["oi_1d"] * (1 if px > px1 else -1)
        if oi and oi7:
            f["oi_7d"] = math.log(oi / oi7)
        level = {}
        for name, col in (("top_acc", 2), ("top_pos", 3), ("crowd", 4)):
            v, _ = last_at(rows, i, cut, col)
            if v:
                level[name] = math.log(v)
        j0 = bisect.bisect_right(times, cut - DAY)
        tk = [rows[j][5] for j in range(j0, i + 1) if rows[j][5]]
        if len(tk) >= 200:
            level["taker"] = math.log(st.fmean(tk))
        for name, v in level.items():
            h = hist[name]
            if len(h) >= 20:
                sd = st.stdev(h[-30:])
                if sd > 0:
                    f[name] = (v - st.fmean(h[-30:])) / sd
            h.append(v)
        if px:
            for hz in (1, 7):
                p2 = closes.get(d + hz * DAY)
                if p2:
                    f[f"fwd{hz}"] = math.log(p2 / px)
            if px1:
                f["ret1"] = math.log(px / px1)
        if d >= START:
            out[d] = f
        d += DAY
    return out


def ranks(xs):
    order = sorted(range(len(xs)), key=lambda i: xs[i])
    r = [0.0] * len(xs)
    i = 0
    while i < len(order):
        j = i
        while j + 1 < len(order) and xs[order[j + 1]] == xs[order[i]]:
            j += 1
        for k in range(i, j + 1):
            r[order[k]] = (i + j) / 2
        i = j + 1
    return r


def spearman(a, b):
    if len(a) < 3:
        return None
    ra, rb = ranks(a), ranks(b)
    try:
        return st.correlation(ra, rb)
    except st.StatisticsError:
        return None


def in_period(d, oos):
    return (d >= SPLIT) if oos else (d < SPLIT)


def main():
    data = {s: daily_features(s) for s in SYMS}
    days = sorted(set().union(*[set(v) for v in data.values()]))
    print(f"coins {', '.join(SYMS)}; {len(days)} days {days[0]:%Y-%m-%d} .. {days[-1]:%Y-%m-%d}; "
          f"cost per side {cost * 1e4:.1f} bps")
    signs = {}
    print("\nfeature  h | in sample: ts_ic   t   xs_ic   t | out of sample: ts_ic   t   xs_ic   t")
    for feat in FEATURES:
        for hz in (1, 7):
            cells = []
            for oos in (False, True):
                ics, ts_t = [], []
                for s in SYMS:
                    pts = [(f[feat], f[f"fwd{hz}"]) for d, f in data[s].items()
                           if in_period(d, oos) and feat in f and f"fwd{hz}" in f]
                    ic = spearman([p[0] for p in pts], [p[1] for p in pts])
                    if ic is not None:
                        ics.append(ic)
                        ts_t.append(ic * math.sqrt(len(pts) / hz))
                xs = []
                for d in days:
                    if not in_period(d, oos):
                        continue
                    pts = [(data[s][d][feat], data[s][d][f"fwd{hz}"]) for s in SYMS
                           if d in data[s] and feat in data[s][d] and f"fwd{hz}" in data[s][d]]
                    if len(pts) >= 4:
                        ic = spearman([p[0] for p in pts], [p[1] for p in pts])
                        if ic is not None:
                            xs.append(ic)
                xs_m = st.fmean(xs)
                xs_t = xs_m / st.stdev(xs) * math.sqrt(len(xs) / hz)
                cells.append((st.fmean(ics), st.fmean(ts_t), xs_m, xs_t))
                if not oos:
                    signs[(feat, hz)] = 1 if st.fmean(ics) > 0 else -1
            (a, b, c, e), (g, h_, i, j) = cells
            print(f"{feat:8s} {hz} | {a:+.3f} {b:+5.2f}  {c:+.3f} {e:+5.2f} | {g:+.3f} {h_:+5.2f}  {i:+.3f} {j:+5.2f}")

    print("\nsign rule per coin (long when the feature is on the in-sample IC's side), "
          "mean of coins, % a year")
    print("feature  h | in sample: gross   net  hold  t(net) | out of sample: gross   net  hold  t(net) | flips/yr | mean position")
    for feat in FEATURES:
        for hz in (1, 7):
            cells = []
            for oos in (False, True):
                g_tot, n_tot, h_tot, flips, years = [], [], [], 0, 0
                net_pos = []
                by_day = {}
                for s in SYMS:
                    pos, g, n, hd, k = 0, 0.0, 0.0, 0.0, 0
                    held = []
                    ds = [d for d in sorted(data[s]) if in_period(d, oos)]
                    for d in ds[::hz]:
                        f = data[s][d]
                        if feat not in f or f"fwd{hz}" not in f:
                            continue
                        want = signs[(feat, hz)] * (1 if f[feat] > 0 else -1)
                        r = f[f"fwd{hz}"]
                        step = math.exp(r) - 1
                        change = abs(want - pos)
                        # A short through +100% in one period wipes the coin's
                        # account: floored at 0.01% of it, not below zero.
                        leg = math.log(max(1 + want * step, 1e-4))
                        g += leg
                        n += leg + math.log(1 - cost * change)
                        by_day.setdefault(d, []).append(leg + math.log(1 - cost * change))
                        hd += r
                        k += change > 0
                        pos = want
                        held.append(want)
                    yrs = len(ds) / 365.25
                    g_tot.append(g / yrs)
                    n_tot.append(n / yrs)
                    h_tot.append(hd / yrs)
                    flips += k / yrs
                    net_pos.append(st.fmean(held) if held else 0.0)
                ann = lambda xs: (math.exp(st.fmean(xs)) - 1) * 100
                port = [st.fmean(v) for _, v in sorted(by_day.items())]
                t_net = st.fmean(port) / st.stdev(port) * math.sqrt(len(port))
                cells.append((ann(g_tot), ann(n_tot), ann(h_tot), flips / len(SYMS), st.fmean(net_pos), t_net))
            (a, b, c, fl, p1, t1), (e, g, h_, fl2, p2, t2) = cells
            print(f"{feat:8s} {hz} | {a:+7.1f} {b:+7.1f} {c:+6.1f} {t1:+5.2f} | {e:+7.1f} {g:+7.1f} {h_:+6.1f} {t2:+5.2f} | {fl:.0f} / {fl2:.0f} | {p1:+.2f} / {p2:+.2f}")


if __name__ == "__main__":
    main()
