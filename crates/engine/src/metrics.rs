//! Metric names the engine records, through the `metrics` facade.
//!
//! Nothing is recorded unless the binary installs a recorder (the CLI's
//! Prometheus exporter); backtests and tests install none, so these calls
//! cost nothing there and results stay deterministic. No money values:
//! whether those are exported at all is the binary's choice.

/// Counter: market events processed.
pub const EVENTS: &str = "tradebot_events_total";
/// Gauge, per `instrument`: close time of the latest candle, Unix seconds.
/// `time() - this` is the feed's age; alert when it exceeds a few bars.
pub const LAST_CANDLE: &str = "tradebot_last_candle_close_seconds";
/// Counter, per `instrument` and `side`: orders the broker accepted.
pub const ORDERS: &str = "tradebot_orders_submitted_total";
/// Counter: cancels the broker accepted.
pub const CANCELS: &str = "tradebot_cancels_requested_total";
/// Counter, per `instrument`, `side` and `liquidity`: fills.
pub const FILLS: &str = "tradebot_fills_total";
/// Counter, per `source` (`risk` or `broker`) and `code` (a Binance error
/// code, or the broker's refusal kind): signals that didn't become orders.
pub const REJECTED: &str = "tradebot_signals_rejected_total";
/// Counter: kill-switch trips (the run's drawdown limit reached).
pub const KILL_SWITCH: &str = "tradebot_kill_switch_total";
/// Counter: days the daily loss limit was reached (`[engine] daily_loss`).
pub const DAILY_LOSS: &str = "tradebot_daily_loss_total";
/// Histogram, per `venue`, `side` and `kind` (`market`, `stop`): each fill
/// of a market or stop-market order against its decision reference, in
/// basis points, positive = worse for the trader (a buy above it, a sell
/// below it). The reference is the last close the order was decided on
/// (market) or its stop price (stop-market): what the paper model slips
/// from. A market order's figure includes the move from that close to
/// the next open, as the backtest's does. Paper runs record the model's
/// own slippage, live runs the venue's. Compare with
/// [`ASSUMED_SLIPPAGE`]. Display and alerting only.
pub const FILL_SLIPPAGE: &str = "tradebot_fill_slippage_bps";
/// Gauge, per `venue`: the slippage the run assumes, in basis points (the
/// paper model's `[paper] slippage_bps`, else the strategy's own
/// `slippage_bps` param), set by the binary at start; absent when neither
/// is configured. What [`FILL_SLIPPAGE`] is judged against.
pub const ASSUMED_SLIPPAGE: &str = "tradebot_assumed_slippage_bps";
/// Histogram, per `venue`: time `Broker::submit` took to return an
/// accepted order (the venue's acknowledgement on a live broker; local
/// work only on a paper one), seconds.
pub const ORDER_ACK: &str = "tradebot_order_ack_seconds";
