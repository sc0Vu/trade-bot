"""Download Binance USDⓈ-M positioning metrics (keyless, data.binance.vision).

    python3 -I research/oi_positioning/fetch.py research/oi_positioning/data 2021-12-01 2026-12-26 BTCUSDT ETHUSDT ...

One zip per symbol and day (5-minute rows: open interest, top-trader and
account long/short ratios, taker buy/sell volume ratio), unpacked into
`<dir>/<SYM>/<SYM>-metrics-<day>.csv`. Days already there are skipped, so
a rerun only fetches what is missing; a 404 (no file that day) is noted in
`<dir>/<SYM>/missing.txt`. Four requests at a time: polite to a public
bucket. Research script, not part of the bot.
"""

import io
import os
import sys
import time
import urllib.error
import urllib.request
import zipfile
from concurrent.futures import ThreadPoolExecutor
from datetime import date, timedelta

BASE = "https://data.binance.vision/data/futures/um/daily/metrics"


def one(out, sym, day):
    path = os.path.join(out, sym, f"{sym}-metrics-{day}.csv")
    if os.path.exists(path):
        return "have"
    url = f"{BASE}/{sym}/{sym}-metrics-{day}.zip"
    for attempt in range(4):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "research-script"})
            with urllib.request.urlopen(req, timeout=30) as r:
                blob = r.read()
            with zipfile.ZipFile(io.BytesIO(blob)) as z:
                name = z.namelist()[0]
                text = z.read(name)
            tmp = path + ".part"
            with open(tmp, "wb") as f:
                f.write(text)
            os.replace(tmp, path)
            return "got"
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return "404"
            time.sleep(2 ** attempt)
        except Exception:
            time.sleep(2 ** attempt)
    return "fail"


def main():
    out, start, end, *syms = sys.argv[1:]
    d0, d1 = date.fromisoformat(start), date.fromisoformat(end)
    days = [str(d0 + timedelta(n)) for n in range((d1 - d0).days + 1)]
    for sym in syms:
        os.makedirs(os.path.join(out, sym), exist_ok=True)
        with ThreadPoolExecutor(4) as pool:
            results = list(pool.map(lambda d: (d, one(out, sym, d)), days))
        missing = [d for d, r in results if r in ("404", "fail")]
        with open(os.path.join(out, sym, "missing.txt"), "w") as f:
            f.write("".join(f"{d}\n" for d in missing))
        counts = {k: sum(1 for _, r in results if r == k) for k in ("have", "got", "404", "fail")}
        print(sym, counts, flush=True)


if __name__ == "__main__":
    main()
