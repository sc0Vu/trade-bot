"""Download Binance spot 1-second klines (daily dumps, keyless) for given days.

Usage: python3 -I fetch_cex.py 2026-12-24 [more days]
Writes data/binance/<SYM>-1s-<day>.csv (open_time_s, close).
"""
import csv
import io
import os
import sys
import zipfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I drops it
from common import http, path

SYMS = ["ETHUSDT", "USDCUSDT", "SOLUSDT"]


def fetch(sym, day):
    out = path("binance", f"{sym}-1s-{day}.csv")
    if os.path.exists(out):
        return out
    url = f"https://data.binance.vision/data/spot/daily/klines/{sym}/1s/{sym}-1s-{day}.zip"
    z = zipfile.ZipFile(io.BytesIO(http(url, raw=True)))
    rows = csv.reader(io.TextIOWrapper(z.open(z.namelist()[0])))
    with open(out, "w") as f:
        for r in rows:
            t = int(r[0])
            # spot dumps switched to microseconds in 2025; normalise to seconds
            t = t // 1_000_000 if t > 10**14 else t // 1000
            f.write(f"{t},{r[4]}\n")
    return out


if __name__ == "__main__":
    for day in sys.argv[1:]:
        for s in SYMS:
            print(fetch(s, day))
