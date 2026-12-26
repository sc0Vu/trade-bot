"""Markdown table of every gaps.py result in data/results/ (one row per run)."""
import glob
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # -I drops it
from common import DATA

rows = [json.load(open(p)) for p in glob.glob(os.path.join(DATA, "results", "gaps-*.json"))]
rows.sort(key=lambda r: (r["key"], r["day"], -r["cex_fee"], r["latency_s"]))
print("| pool | day | CEX fee | latency | |gap| p50/p99 bps | > pool fee | size | profitable | episodes | "
      "len p90 | reachable | $/day reachable | $/day all episodes |")
print("|---|---|---|---|---|---|---|---|---|---|---|---|")
for r in rows:
    for S, z in r["sizes"].items():
        print(f"| {r['key']} | {r['day']} | {r['cex_fee']:.2%} | {r['latency_s']} {r['unit']} | "
              f"{r['abs_gap_bps']['0.5']:.1f} / {r['abs_gap_bps']['0.99']:.1f} | {r['share_gt_pool_fee']:.1%} | "
              f"${int(S):,} | {z['share_profitable']:.3%} | {z['episodes']} | {z['dur_p90']} | "
              f"{z['reachable_episodes']} | {z['reachable_usd_day']:.0f} | {z['best_case_usd_day']:.0f} |")
