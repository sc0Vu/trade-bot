"""Binance spot book snapshot: average-price impact of a market order of $1k/$10k/$100k.

One keyless request per symbol (data-api.binance.vision /api/v3/depth, limit 5000).
A single snapshot: the book thins in fast markets, exactly when gaps open.

Usage: python3 -I cex_depth.py [SYMBOL ...]
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I drops it
from common import http


def walk(levels, usd):
    spent, qty = 0.0, 0.0
    for p, q in levels:
        p, q = float(p), float(q)
        take = min(q, (usd - spent) / p)
        spent += take * p
        qty += take
        if spent >= usd - 1e-9:
            return spent / qty
    return None


for sym in sys.argv[1:] or ["ETHUSDT", "SOLUSDT", "ETHUSDC"]:
    d = http(f"https://data-api.binance.vision/api/v3/depth?symbol={sym}&limit=5000")
    bid, ask = float(d["bids"][0][0]), float(d["asks"][0][0])
    mid = (bid + ask) / 2
    out = []
    for usd in (1e3, 1e4, 1e5):
        a = walk(d["asks"], usd)
        out.append(f"${usd:,.0f}: {(a / mid - 1) * 1e4:.2f} bps" if a else f"${usd:,.0f}: book too thin")
    print(f"{sym} spread {(ask - bid) / mid * 1e4:.2f} bps; buy impact vs mid " + ", ".join(out))
