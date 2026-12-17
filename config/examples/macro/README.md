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

### More measurements (2026-12-15, not shipped as examples)

**ETFs on eToro, VIX term structure.** SPY and QQQ daily (24/5 bars),
2019-01-01 to 2026-12-01, $9,000 per entry of $10,000, fee 0.02%, 5 bps,
dividends replayed (70% after US withholding; rerun 2026-12-17):

| | SPY | QQQ |
|---|---|---|
| buy and hold | 29,031 (dd 30.7%, Sharpe 0.87) | 41,116 (33.6%, 0.91) |
| sma_trend 50 | 16,515 (14.4%, 0.81) | 20,091 (14.6%, 0.90) |
| regime_trend | 14,660 (13.4%, 0.71) | 16,230 (15.1%, 0.69) |
| regime_trend + term gate | 14,314 (13.5%, 0.67) | 16,040 (14.5%, 0.69) |
| hold unless VIX/VIX3M > 1.1 | 25,457 (19.5%, 1.08) | 29,532 (27.6%, 1.00) |

The last row looks like an edge but is two episodes (February 2020 and
April 2025) and the best of three thresholds tried. Checked on the
Nasdaq Composite from 2009 (close to close, outside the engine, 5 bps
per switch): over 2009–2017 every threshold (0.9–1.2) trails holding,
and none cuts the worst drawdown (36%, the slow 2022 fall, when the curve
barely inverted). No edge.

**Crypto Fear & Greed on BTC.** BTCUSDT 4h, 2018-03-01 to 2026-12-01,
$1,000 per entry of $3,000, fee 0.1%, 5 bps. Contrarian (buy at or below
a fear level, sell at or above a greed level) trails buy and hold in
every setting tried: 2,428–5,135 against 7,748. Reading it as momentum
(long only while the index is at or above 60) gives 6,788 (dd 13.5%,
Sharpe 0.99) against sma_trend 300's 9,789 (27.3%, 0.94). The index is
built largely from price momentum and volatility, so it mostly repeats
the trend rule. Walk-forward (365/90 days, Sharpe, 31 windows), picks
chained:

| | Grid | Picks | Median |
|---|---|---|---|
| F&G momentum + trend filter | min_fng {40, 50, 60, 70} × trend {120, 300} bars | +221.6% | +112.5%* |
| F&G contrarian | buy_below {10, 20, 30} × sell_above {50, 75, 90} | +16.3% | +3.7% |
| sma_trend | sma_period {60, 120, 300, 600} | +276.4% | +269.7% |

\* The grid also held a trend period of 1, which never buys, so this
median is too low. Compare the picks: adding the index to the trend
rule cost 55 points out of sample. No edge.
