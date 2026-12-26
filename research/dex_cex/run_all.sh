#!/bin/sh
# Reproduce the DEX/CEX study. Keyless public endpoints only; downloads cached in data/.
# Mainnet logs are pruned by public nodes after ~2-3 days: fetch eth days promptly.
set -e
cd "$(dirname "$0")"
DAYS="2026-12-24 2026-12-25"
python3 -I fetch_cex.py $DAYS
python3 -I fetch_dex_evm.py eth-uni500 2026-12-25
python3 -I fetch_dex_evm.py arb-uni500 $DAYS
python3 -I fetch_dex_evm.py base-aero 2026-12-25
python3 -I fetch_dex_evm.py base-uni3000 2026-12-25
for p in eth-uni500:2026-12-25 arb-uni500:2026-12-24 arb-uni500:2026-12-25 base-aero:2026-12-25 base-uni3000:2026-12-25; do
  k=${p%%:*}; d=${p#*:}
  python3 -I infer_fee.py "$k" "$d"
  for fee in 0.001 0.0002 0.0001; do
    for lat in 1 2; do python3 -I gaps.py "$k" "$d" "$fee" "$lat" > /dev/null; done
  done
done
python3 -I summarize.py
python3 -I cex_depth.py
python3 -I solana_orca.py collect 6 240
python3 -I solana_orca.py analyze 2026-12-25
python3 -I hl_vs_binance.py 365 3
python3 -I hl_vs_binance.py 180 3
