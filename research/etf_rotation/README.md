# ETF dual momentum and risk parity (not yet measured)

Params ready for `trade-bot sweep` / `backtest` once eToro's history endpoint
answers again (503 DEPENDENCY_UNAVAILABLE on 2026-12-27 and 2026-12-28).

Basket SPY, EFA, IEF, GLD; capital 9800 of 10,000; fee 0 (eToro ETFs);
dividends from `config/dividends/etoro.toml`.

- `dm-grid.toml`: dual momentum = `top_k_momentum` k 1, `min_momentum` 0,
  monthly, lookback {63, 126, 252}; `dmt-grid.toml` adds `trend_period` {100, 200}.
- `rp-grid.toml`: `risk_parity`, vol_period {20, 60, 120} x band {0.05, 0.10}.
- `ew.toml`: equal-weight hold (rebalance 0.25 each, band 0.99); `spy.toml`: SPY hold.

Fetch first (300 warm-up bars before 2020):

    trade-bot fetch-data --venue etoro --symbol TLT,IEF,GLD,EFA,SPY,QQQ --interval 1d --from 2018-06-01

Then, per grid:

    trade-bot sweep --venue etoro --interval 1d --from 2020-01-01 --to 2026-12-01 \
      --initial-cash 10000 --slippage-bps 5 --slippage-extended-bps 6 \
      --slippage-overnight-bps 12 --history-len 300 --train-days 365 \
      --test-days 90 --objective sharpe --strategy top_k_momentum --params research/etf_rotation/dm-grid.toml

Slippage 5/6/12 bps: plain eToro daily bars open 21:00 UTC (extended
session); TLT/IEF/GLD/EFA spreads unmeasured, so the README's conservative rates.
