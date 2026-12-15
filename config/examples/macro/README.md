# Market-indicator examples

Backtest params for strategies that read market-wide series (VIX, the
S&P 500, credit spreads) through `ctx.indicator`. A run gets the same
series from its config's `[indicators] series` (without it a gated
strategy never buys: it sees no data, which counts as risk-off).

| File | What |
|---|---|
| `params/rhai-regime_trend.toml` | `strategies/regime_trend.rhai`: sma_trend gated by VIX ≤ 25 and the S&P 500 above its 200-day mean |
| `params/rhai-regime_trend-term.toml` | the same, plus the VIX term structure: out while VIX is above the 3-month VIX (`vix_term_max = "1"`, series `vix3m`) |
| `params/sma_trend-btc4h.toml` | the same trend rule, no gate |
| `params/buy_and_hold-btc.toml` | the benchmark |

Verify locally (from the repo root):

```
make macro-data       # VIX, S&P 500, ... from Cboe/FRED + BTC 4h klines since 2017-09-07
make macro-backtest   # the four above, same dates, cash and costs
```

`MACRO_FROM` / `MACRO_TO` change the window (default 2018-01-01 to
2026-12-01). The fetch starts on 2017-09-07: Binance's 4h history has a bar
at 2017-09-06 16:00 UTC whose close time equals its open time, which the
fetch refuses.

Each replayed value is taken as known after its source publishes it: 2
days after the day it describes for VIX, VIX3M and the S&P 500 (the sources
record no publication time; erring late only delays a reaction, erring
early would let the backtest trade on news it couldn't have had); the
backtest prints the delay per series. See the README's "Market
indicators".

Measured 2026-12-07, BTC 4h, 2018-01-01 to 2026-12-01, 1000 per entry out
of 3000 cash, fee 0.1%, slippage 5 bps:

| | Final equity | Return | Max drawdown | Sharpe | Round trips |
|---|---|---|---|---|---|
| regime_trend | 3816.44 | +27.2% | 20.14% | 0.31 | 521 |
| regime_trend + term gate | 3707.83 | +23.6% | 20.25% | 0.28 | 522 |
| sma_trend | 4473.35 | +49.1% | 24.65% | 0.42 | 659 |
| buy_and_hold | 6430.23 | +114.3% | 55.31% | 0.43 | |

The gate cost 22 points of return for 4.5 points less drawdown: no edge on
these params. One parameter set, untuned; so a walk-forward sweep followed
(`trade-bot sweep`, picked by Sharpe on 365 days, scored on the next 90,
32 windows, same window, cash and costs; measured 2026-12-07):

| | Grid | Picks, chained | Median combination | Pick beat median |
|---|---|---|---|---|
| regime_trend | sma_period {20, 50, 100} × vix_max {20, 25, 30} × sp500_days {50, 200} | +83.0% | +27.3% | 20 of 32 |
| sma_trend | sma_period {20, 50, 100} | +109.9% | +63.8% | 18 of 32 |

Tuned out of sample, the gate still trails the ungated rule: no edge
found. Picks favour sma_period 100 in both.

The term-structure gate (measured 2026-12-15, same window, cash and
costs) adds one more exit, not a better one. Of 2,240 trading days in
the window, VIX was above VIX3M on 193, and on 125 of those VIX was
already above 25. The 68 extra risk-off days cost 3.6 points of return
and saved no drawdown.
