# Monitoring stack

(`service/` holds the systemd and launchd templates `trade-bot service
install` fills in; see the README, "Running as a service". `vps/` is the
guide to running the bot on a rented server: [`vps/README.md`](vps/README.md).)

Prometheus (metrics), Alertmanager (alerts), Loki with Grafana Alloy (logs)
and Grafana for a running bot.

1. Turn on metrics and the log file in `config/config.toml`:
   ```toml
   [metrics]
   enabled = true
   # include_money = true   # positions and P&L on the dashboard

   [log]
   file = "data/logs/run.jsonl"   # Alloy tails data/logs/*.jsonl
   ```
2. Start the stack and the bot:
   ```sh
   docker compose -f deploy/docker-compose.yml up -d
   make run-paper
   ```
3. Open Grafana at http://localhost:3000 (admin / admin on first login);
   the **trade-bot** dashboard is provisioned. Prometheus is at
   http://localhost:9090, with alerts under *Alerts*.

The dashboard's last panels come from Loki: warnings and errors over
time, and the log lines themselves. Order, cancel and fill lines show the
client order id Binance and the order journal hold (`tbmvqk2hzs-o-2`:
run tag, then the engine's per-run id), so one search finds an order in
the logs, in `/orders` and on Binance. Type it into the dashboard's *log
search* box, or query Loki directly:
```
{job="trade-bot", level="WARN"}
{job="trade-bot"} |= "tbmvqk2hzs-o-2"
```
The bot rotates the file itself by size (`[log] max_mb`, default 100;
`keep`, default 5): `run.jsonl` is renamed `run.jsonl.1` and a new one
started. Alloy follows the rename and finishes the old file; the rotated
names don't match `*.jsonl`, so nothing is shipped twice. To rotate with
logrotate instead, set `max_mb = 0` and use `copytruncate`. On Linux the
service's stdout also goes to the systemd journal, which Alloy can read
with `loki.source.journal` instead of a file (set `[log] format = "json"`).

Alerts reach nobody until you give Alertmanager a receiver: edit
`alertmanager/alertmanager.yml` (email, Slack, Telegram, a webhook).

| Alert | Fires when |
|---|---|
| `TradeBotDown` | `/metrics` unreachable for 1 min |
| `FeedStale` | No closed candle for over 150 s (1m bars; scale for others) |
| `KillSwitchTripped` | The run's drawdown limit was reached: everything closed, restart refused until cleared |
| `DailyLossLimitHit` | The day's loss reached `[engine] daily_loss`: new positions refused until the next UTC day |
| `SignalsRejected` | More than 3 refusals of one kind in 15 min |
| `BinanceErrors` | More than 5 errors on one endpoint in 5 min |
| `BinanceSlow` | p99 latency over 2 s for 5 min |
| `SlippageAboveAssumed` | p95 of 6 h of market/stop fill slippage (5+ fills) over 3x the assumed rate (at least 5 bps) |
| `OrderAckSlow` | p95 time for the venue to accept an order over 2 s in the last hour |
| `BooksVenueMismatch` | A reconcile or account check found the books and the venue apart, or booked a trade the bot didn't place |
| `FillsRecoveredAtStartup` | Startup reconcile found fills made while the bot was down |
| `TradeBotMemoryHigh` | Resident memory over 500 MB for 10 min |
| `BinanceRateLimited` | Binance answered 429 or 418 in the last 10 min |
| `BinanceWeightHigh` | Over 4000 of the 4800 weight budget for 5 min |
| `RateLimiterWaiting` | The limiter held requests more than 5 times in 15 min |
| `FeedReconnecting` | The market-data feed reconnected more than 3 times in an hour |
| `UserStreamDown` | The user data stream has been down 10 min (every order polled each event) |

The "any rise" alerts (kill switch, daily loss, mismatch, fills recovered,
rate limited) watch counters the exporter registers at 0 when it starts
(mismatch: per whitelisted venue and kind), so the first trip is a rise
`increase()` sees; each rule also fires on a series first seen above 0, a
trip before the first scrape. A trip that ends the process before any
scrape (the kill switch, a `balance`/`position`/`orphan` mismatch) may never
reach Prometheus: `TradeBotDown` fires and the error line in the shipped
log (`[log] file`, Loki) is the record of why.

Execution metrics, for every venue and for paper runs (whose slippage is
the model's own): `tradebot_fill_slippage_bps` (histogram by `venue`,
`side`, `kind`: each market fill against the close it was decided on,
each stop-market fill against its stop; positive = worse for the trader;
a market fill includes the move from that close to the next open),
`tradebot_assumed_slippage_bps` (gauge by `venue`: `[paper] slippage_bps`,
else the strategy's `slippage_bps` param), `tradebot_order_ack_seconds`
(histogram by `venue`: how long the venue took to accept an order) and
`tradebot_reconcile_mismatch_total` (counter by `venue`, `kind`:
`balance`, `position`, `orphan`, `adopted`, `outside_close`). Both
histograms are exported as buckets, so quantiles span hours of sparse
fills. The dashboard has a panel for each.

Ports: copy `deploy/.env.example` to `deploy/.env` to change the stack's
host ports (`GRAFANA_PORT`, `PROMETHEUS_PORT`, `ALERTMANAGER_PORT`,
`LOKI_PORT`) or where Prometheus finds the bot
(`TRADEBOT_METRICS_TARGET`). The bot's own ports are in its config:
`[metrics] listen` and `[api] listen` (or `BOT_METRICS__LISTEN`,
`BOT_API__LISTEN`). Change the metrics port in both places.

Networking: the bot binds `127.0.0.1:9184`. The compose Prometheus reaches
it as `host.docker.internal`, which Docker Desktop maps to the host's
loopback. On Linux, run Prometheus on the host, or bind the bot to the
docker bridge address (`metrics.listen`, with `metrics.allow_public`).
All stack ports bind to `127.0.0.1` (Loki at http://localhost:3100).

## Other backends

Nothing here is Grafana-specific; the bot exposes Prometheus `/metrics`
and writes JSON lines.
- **Grafana Cloud**: point `loki.write` in `alloy/config.alloy` at your
  stack's Loki URL with `basic_auth`, and add a `prometheus.scrape` +
  `prometheus.remote_write` pair for the metrics.
- **Datadog**: the agent's OpenMetrics check scrapes `/metrics`; its log
  collection tails the file (`type: file`, `source: trade-bot`). The JSON
  keys `message` and `level` map onto Datadog's without remapping.
- **Vector, Fluent Bit, ELK, OpenTelemetry Collector**: tail the file as
  JSON lines (`timestamp` is RFC 3339, UTC) and scrape `/metrics`.
- **Containers / systemd**: `[log] format = "json"` puts the same lines
  on stdout for `docker logs`, journald or Kubernetes collectors.

Checking the configuration (needs `promtool`, `amtool`, and Docker for
Loki and Alloy):
```sh
promtool check rules deploy/prometheus/alerts.yml
promtool test rules deploy/prometheus/alerts_test.yml
amtool check-config deploy/alertmanager/alertmanager.yml
docker compose -f deploy/docker-compose.yml run --rm loki -config.file=/etc/loki/loki.yml -verify-config
docker compose -f deploy/docker-compose.yml run --rm alloy fmt /etc/alloy/config.alloy
```
