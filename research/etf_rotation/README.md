# ETF dual momentum and risk parity

Basket SPY, EFA, IEF, GLD; capital 9800 of 10,000; fee 0 (eToro ETFs);
dividends from `config/dividends/etoro.toml`.

- `dm-grid.toml`: dual momentum = `top_k_momentum` k 1, `min_momentum` 0,
  monthly, lookback {63, 126, 252}; `dmt-grid.toml` adds `trend_period` {100, 200}.
- `rp-grid.toml`: `risk_parity`, vol_period {20, 60, 120} x band {0.05, 0.10}.
- `ew.toml`: equal-weight hold (rebalance 0.25 each, band 0.2: bought at
  the start, traded back only if a weight drifts 20 points; it never did);
  `spy.toml`: SPY hold.

## Measured 2026-12-28 (results `etf-dual-momentum`, `etf-risk-parity`)

eToro's history endpoint answered 503 DEPENDENCY_UNAVAILABLE on 2026-12-27
and 28, so EFA, IEF and GLD were cached through `fetch-data`'s fallback to
the recent-bars endpoint: the newest 1000 daily bars, back to 2022-11-14
(GLD 2022-11-22). With 300 bars of warm-up the window is 2024-02-20 to
2026-12-24, and the walk-forward has seven 90-day tests after 365 days of
training (the planned 2020 start needs the older bars).

    trade-bot fetch-data --venue etoro --symbol SPY,EFA,IEF,GLD --interval 1d --from 2018-06-01

    trade-bot sweep --venue etoro --symbol SPY,EFA,IEF,GLD --interval 1d \
      --from 2024-02-20 --to 2026-12-24 --initial-cash 10000 --slippage-bps 5 \
      --slippage-extended-bps 6 --slippage-overnight-bps 12 --history-len 300 \
      --train-days 365 --test-days 90 --objective sharpe \
      --strategy top_k_momentum --params research/etf_rotation/dm-grid.toml

| | whole window | max dd | Sharpe | out of sample, chained |
|---|---|---|---|---|
| dual momentum, lookback 252 (`dm.toml`) | +70.3% | 28.8% | 0.97 | picks +22.7% (median +32.5%) |
| + trend 100, lookback 252 (hindsight best) | +90.9% | 18.8% | 1.29 | picks +37.0% (median +39.8%) |
| risk parity, vol 120, band 0.05 (hindsight best) | +34.0% | 7.3% | 1.35 | picks +18.7% (median +18.2%) |
| equal-weight hold | +41.7% | 15.1% | 1.08 | +25.9% |
| SPY hold | +48.8% | 18.2% | 1.01 | +29.1% |

Over the window GLD rose 77%, SPY 49%, EFA 32%, IEF fell 3%.

Dual momentum with the trend filter leads SPY by 42 points, but the
bootstrap's 5–95% range of that lead is −45 to +160 points and the picks
beat the median combination in 1 of 7 windows: inconclusive until the
older bars can be fetched. Risk parity halves the drawdown and trails both
holds, even at zero cost: risk only.

Slippage 5/6/12 bps: plain eToro daily bars open 21:00 UTC (extended
session); TLT/IEF/GLD/EFA spreads unmeasured, so the README's conservative rates.
