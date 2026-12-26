#!/bin/bash
# The benchmark for site/results.json "funding-spread-24-perps": holding
# each of the 24 USDⓈ-M perpetuals long at 1x as its own $1,000 account
# (funding paid and received), averaged = $1,000 held equally, never
# rebalanced. Research script, not an example to run.
#
#   trade-bot fetch-data --venue binance-usdm --symbol <the 24 below, comma-separated> --interval 4h --from 2021-06-01
#   bash research/funding_spread_hold.sh 2022-01-01 2026-11-20        # one backtest per coin
#   bash research/funding_spread_hold.sh 2022-01-01 2026-11-20 walk   # the sweep's test windows
#
# `walk` runs `sweep` (365-day train, 90-day test, as the strategy's) per
# coin and chains the mean of the 24 coins' test returns window by window:
# each window starts flat from $1,000, as the strategy's do.
# Brackets come from fetch-data (signed: a demo key works). TRADE_BOT
# names the binary (default trade-bot on PATH). The Hyperliquid check:
#   VENUE=hyperliquid SUFFIX= FEE=0.00045 COINS="BTC ETH ..." bash research/funding_spread_hold.sh ...
set -eu
from=${1:?from date}
to=${2:?to date}
mode=${3:-once}
bin=${TRADE_BOT:-trade-bot}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
coins=${COINS:-"BTC ETH SOL BNB XRP DOGE ADA AVAX LINK LTC DOT ATOM FIL TRX ETC BCH NEAR UNI AAVE XLM SAND AXS ALGO VET"}
venue=${VENUE:-binance-usdm}
suffix=${SUFFIX-USDT}
fee=${FEE:-0.0005}
common=(--venue "$venue" --strategy buy_and_hold --interval 4h --from "$from" --to "$to"
  --initial-cash 1000 --fee "$fee" --slippage-bps 2 --leverage 1 --margin isolated)
if [ "$mode" = walk ]; then
  for coin in $coins; do
    sym=${coin}${suffix}
    printf 'coin = "%s"\nquote_amount = "990"\nfee = "%s"\n[sweep]\nslippage_bps = ["2"]\n' "$sym" "$fee" >"$work/hold.toml"
    "$bin" sweep "${common[@]}" --params "$work/hold.toml" --symbol "$sym" --history-len 50 \
      --train-days 365 --test-days 90 --objective sharpe 2>/dev/null |
      awk -v c="$sym" '$1 ~ /^[0-9]+$/ && NF >= 8 { sub("%", "", $6); print c, $1, $3, $6 }'
  done >"$work/rows"
  awk '{ sum[$2] += $4; n[$2]++; span[$2] = $3 }
    END {
      eq = 1
      for (w = 1; w in sum; w++) {
        r = sum[w] / n[w] / 100; eq *= 1 + r
        printf "window %2d %s  mean of %d coins %+7.2f%%\n", w, span[w], n[w], r * 100
      }
      printf "\nequal-weight hold, test windows chained: %+.2f%%\n", (eq - 1) * 100
    }' "$work/rows"
  exit
fi
printf '%-10s %12s %9s\n' coin equity drawdown
for coin in $coins; do
  sym=${coin}${suffix}
  printf 'coin = "%s"\nquote_amount = "990"\nfee = "%s"\nslippage_bps = "2"\n' "$sym" "$fee" >"$work/hold.toml"
  "$bin" backtest "${common[@]}" --params "$work/hold.toml" --symbol "$sym" 2>/dev/null |
    awk -v c="$sym" '/^final equity/ { eq = $3 } /^max drawdown/ { dd = $3 }
      END { printf "%-10s %12.2f %9s\n", c, eq, dd }'
done | tee "$work/rows"
awk '{ total += $2; n++ } END { printf "\n%d accounts of $1,000: %.2f; equal-weight $1,000 held: %.2f\n", n, total, total / n }' "$work/rows"
