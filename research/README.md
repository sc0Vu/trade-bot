# Research scripts

The scripts behind results on the project page's
[Results](https://sc0vu.github.io/trade-bot/results.html) tab
(`site/results.json`) that no built-in strategy or example covers. They
are kept so those numbers can be reproduced, not as strategies to run:
every one of them measured no edge.

| File | Result |
|---|---|
| `term_hold.rhai` | `vix-term-etf`: hold SPY / QQQ unless VIX / VIX3M is above a threshold |
| `fng.rhai` | `fng-btc`, `fng-btc-walk-forward`: BTC on Crypto Fear & Greed |
| `vix_term_nasdaq.py` | `vix-term-nasdaq`: the same term rule on the Nasdaq since 2009, outside the engine |
| `macro_gates.rhai` | `macro-gates`: sma_trend gated by the yield curve, the real yield's rise or the Baa spread (SPY, BTC) |
| `tsmom_perps.sh` | `tsmom-long-short-ten-perps`: tsmom_long_short against holding on ten USDⓈ-M perpetuals |
| `hour_of_day.py` | `hour-of-day-btc`: BTC's hourly and weekday mean returns against the cost of trading in and out daily, outside the engine |

The `.rhai` files need a build with the `rhai` feature. Each result's
params and commands are in `site/results.json`; a test builds every
result's strategy with its params, so they can't silently stop loading.
