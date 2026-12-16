#!/bin/bash
# tsmom_long_short (2x isolated) against holding each perpetual (1x) on ten
# Binance USDⓈ-M coins, one coin per run with the same params as the BTC
# result, then summed as ten $1,000 accounts. Research script behind
# site/results.json "tsmom-long-short-ten-perps", not an example to run.
#
#   trade-bot fetch-data --venue binance-usdm --symbol BTCUSDT,ETHUSDT,SOLUSDT,BNBUSDT,XRPUSDT,DOGEUSDT,ADAUSDT,AVAXUSDT,LINKUSDT,LTCUSDT --interval 4h --from 2021-06-01
#   bash research/tsmom_perps.sh 2022-01-01 2026-11-01
#   bash research/tsmom_perps.sh 2023-01-01 2026-11-01
#
# Brackets come from fetch-data (signed: a demo key works). TRADE_BOT
# names the binary (default trade-bot on PATH).
set -eu
from=${1:?from date}
to=${2:?to date}
bin=${TRADE_BOT:-trade-bot}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
printf '%-10s %-6s %12s %9s %8s %9s\n' coin run equity drawdown sharpe refused
for coin in BTC ETH SOL BNB XRP DOGE ADA AVAX LINK LTC; do
  sym=${coin}USDT
  printf 'coins = ["%s"]\ncapital = "1000"\nlookback = 180\nvol_period = 42\ntarget_vol = "0.5"\nmax_weight = "1"\nband = "0.2"\nfee = "0.0005"\nslippage_bps = "2"\n' \
    "$sym" >"$work/tsmom.toml"
  printf 'coin = "%s"\nquote_amount = "990"\nfee = "0.0005"\nslippage_bps = "2"\n' "$sym" >"$work/hold.toml"
  for run in "tsmom tsmom_long_short 2" "hold buy_and_hold 1"; do
    read -r name strategy leverage <<<"$run"
    "$bin" backtest --venue binance-usdm --strategy "$strategy" --params "$work/$name.toml" --symbol "$sym" \
      --interval 4h --from "$from" --to "$to" --initial-cash 1000 --fee 0.0005 --slippage-bps 2 \
      --leverage "$leverage" --margin isolated 2>/dev/null |
      awk -v c="$sym" -v r="$name" '
        /^final equity/ { eq = $3 } /^max drawdown/ { dd = $3 } /^sharpe \(ann/ { sh = $3 }
        /^rejected/ { rej = $3 }
        END { printf "%-10s %-6s %12.2f %9s %8.3f %9d\n", c, r, eq, dd, sh, rej }'
  done
done | tee "$work/rows"
awk '{ total[$2] += $3 } END {
  printf "\nten $1,000 accounts: tsmom %.2f, hold %.2f (of 10000)\n", total["tsmom"], total["hold"] }' "$work/rows"
