"""Shared helpers for the DEX/CEX research scripts.

Keyless public endpoints only: no API token from the environment is ever read.
Every request is spaced (``polite``) and every download cached under ``data/``.
"""
import json
import os
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
DATA = os.path.join(HERE, "data")
UA = {"User-Agent": "trade-bot-research/0.1", "Accept": "application/json"}
_last = [0.0]
GAP = [0.35]  # default spacing; scripts may raise it for strict hosts


def polite(min_gap=None):
    """Sleep so consecutive requests are at least ``min_gap`` seconds apart."""
    min_gap = max(GAP[0], min_gap or 0)
    wait = _last[0] + min_gap - time.time()
    if wait > 0:
        time.sleep(wait)
    _last[0] = time.time()


def http(url, body=None, tries=6, min_gap=None, raw=False):
    """GET (or POST JSON ``body``) with backoff on 429/5xx."""
    for i in range(tries):
        polite(min_gap)
        data = None if body is None else json.dumps(body).encode()
        headers = dict(UA)
        if body is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                out = r.read()
                return out if raw else json.loads(out)
        except urllib.error.HTTPError as e:
            if e.code in (429, 500, 502, 503, 504, 520, 525) and i < tries - 1:
                time.sleep(2 ** i)
                continue
            raise
        except (urllib.error.URLError, TimeoutError):
            if i < tries - 1:
                time.sleep(2 ** i)
                continue
            raise


def rpc(url, method, params, min_gap=None):
    """One JSON-RPC call; raises on an RPC error object."""
    r = http(url, {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}, min_gap=min_gap)
    if "error" in r:
        raise RuntimeError(f"{method}: {r['error']}")
    return r["result"]


def path(*parts):
    p = os.path.join(DATA, *parts)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    return p


def pct(sorted_vals, q):
    """Nearest-rank percentile of an already sorted list."""
    if not sorted_vals:
        return float("nan")
    k = min(len(sorted_vals) - 1, max(0, int(round(q * (len(sorted_vals) - 1)))))
    return sorted_vals[k]
