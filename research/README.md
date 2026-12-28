# Research scripts

The scripts behind results on the project page's
[Results](https://sc0vu.github.io/trade-bot/results.html) tab
(`site/results.json`) that no built-in strategy or example covers. They
are kept so those numbers can be reproduced, not as strategies to run:
every one of them measured no edge (`funding-spread-perps`: inconclusive, not robust; `vol-managed-spy`: lower risk, not more return).

| File | Result |
|---|---|
| `term_hold.rhai` | `vix-term-etf`: hold SPY / QQQ unless VIX / VIX3M is above a threshold |
| `fng.rhai` | `fng-btc`, `fng-btc-walk-forward`: BTC on Crypto Fear & Greed |
| `vix_term_nasdaq.py` | `vix-term-nasdaq`: the same term rule on the Nasdaq since 2009, outside the engine |
| `macro_gates.rhai` | `macro-gates`: sma_trend gated by the yield curve, the real yield's rise or the Baa spread (SPY, BTC) |
| `net_liquidity.rhai` | `net-liquidity-gate`: BTC and QQQ held, or traded on their trend, only while Fed net liquidity grows |
| `tsmom_perps.sh` | `tsmom-long-short-ten-perps`: tsmom_long_short against holding on ten USDⓈ-M perpetuals |
| `hour_of_day.py` | `hour-of-day-btc`: BTC's hourly and weekday mean returns against the cost of trading in and out daily, outside the engine |
| `funding_spread_hold.sh` | `funding-spread-perps`: holding the same perpetuals equally (one backtest per coin, or the sweep's test windows chained) |
| `funding_spread_pit.py` | `funding-spread-perps`: the rule on a point-in-time universe (the 40 most traded Binance perps of December 2021, delisted ones included), outside the engine |
| `fomc/` | `pre-fomc-drift-spy`: SPY held only from 24 hours to 1 hour before each scheduled FOMC statement (`pre_fomc.rhai`; `params.toml` = the Fed's calendar 2018–2026, sourced), and `placebo.py`: per-event statistics and random-day placebo, outside the engine |
| `vol_managed.py` | `vol-managed-spy`: Moreira and Muir's monthly inverse-variance SPY, uncapped and capped, financed at the bill rate, outside the engine (the engine rows use the built-in `vol_target`) |
| `oi_positioning/` | `oi-positioning-perps`: open interest, long/short ratios and taker ratio against the next day's and week's return on six perpetuals (`fetch.py` downloads, `analyze.py` measures), outside the engine |

The `.rhai` files need a build with the `rhai` feature. Each result's
params and commands are in `site/results.json`; a test builds every
result's strategy with its params, so they can't silently stop loading.
