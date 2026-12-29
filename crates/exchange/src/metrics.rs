//! Metric names the venue client records, through the `metrics` facade.
//! Nothing is recorded unless the binary installs a recorder. Labels are
//! bounded: endpoint paths and error codes, never ids or amounts.

/// Histogram, per `method` and `path`: Binance REST request time, seconds.
pub const BINANCE_REQUEST: &str = "tradebot_binance_request_seconds";
/// Counter, per `path` and `code` (a Binance error code, or `http` for a
/// transport failure or non-JSON error): failed Binance REST requests.
pub const BINANCE_ERRORS: &str = "tradebot_binance_errors_total";
/// Gauge: request weight spent in the last minute, by the rate limiter's
/// count (Binance's own reports included).
pub const BINANCE_WEIGHT_USED: &str = "tradebot_binance_weight_used";
/// Counter: requests the rate limiter made wait.
pub const RATE_LIMIT_WAITS: &str = "tradebot_rate_limit_waits_total";
/// Counter: 429/418 replies (Binance rate-limited or banned the IP).
pub const RATE_LIMITED: &str = "tradebot_binance_rate_limited_total";
/// Counter: times the live feed was lost and reconnected.
pub const FEED_RECONNECTS: &str = "tradebot_feed_reconnects_total";
/// Gauge: 1 while the user data stream is subscribed, else 0 (orders are
/// then all polled every event).
pub const USER_STREAM_UP: &str = "tradebot_user_stream_up";
/// Counter: subscribed user data streams that ended (drop, silence,
/// terminated) and were reconnected.
pub const USER_STREAM_DROPS: &str = "tradebot_user_stream_drops_total";
/// Counter: candles delivered as history-only backfill (warm-up and gaps).
pub const FEED_BACKFILLED: &str = "tradebot_feed_backfilled_total";
/// Counter, per `phase` (`startup`, `exit`): journal orders reconcile
/// closed.
pub const RECONCILE_ORDERS: &str = "tradebot_reconcile_orders_closed_total";
/// Counter, per `phase`: fills reconcile recorded that the books lacked.
pub const RECONCILE_FILLS: &str = "tradebot_reconcile_fills_recovered_total";
/// Counter, per `venue` and `kind`: differences between the books and the
/// account that a reconcile or account check found (counted by `mismatch`).
/// `balance`: the books hold more of a coin than the account (spot; the
/// run stops or refuses to start). `position`: the books' position differs
/// from the venue's with nothing to explain it (stops / refuses).
/// `orphan`: an open order of this bot missing from the books (start
/// refused). `adopted`: a venue trade the bot didn't place booked as its
/// own (USDⓈ-M liquidation, deleverage, a manual trade). `outside_close`:
/// a position closed outside the bot booked from the venue's history
/// (eToro). Every one wants a person to look.
pub const RECONCILE_MISMATCH: &str = "tradebot_reconcile_mismatch_total";

/// Every `kind` label of [`RECONCILE_MISMATCH`]: the exporter registers
/// each per whitelisted venue at 0 when it starts, so the first mismatch
/// is a rise Prometheus' `increase()` can see.
pub const MISMATCH_KINDS: &[&str] = &["balance", "position", "orphan", "adopted", "outside_close"];

/// Counts one [`RECONCILE_MISMATCH`] of `kind` (one of [`MISMATCH_KINDS`])
/// on `venue`.
pub(crate) fn mismatch(venue: &bot_core::VenueId, kind: &'static str) {
    debug_assert!(
        MISMATCH_KINDS.contains(&kind),
        "unlisted mismatch kind {kind}"
    );
    metrics::counter!(RECONCILE_MISMATCH, "venue" => venue.to_string(), "kind" => kind)
        .increment(1);
}

/// Reading [`RECONCILE_MISMATCH`] back in tests.
#[cfg(test)]
pub(crate) fn mismatches(
    snapshotter: &metrics_util::debugging::Snapshotter,
    venue: &str,
    kind: &str,
) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .find_map(|(k, _, _, v)| {
            let labelled =
                |key: &str, val: &str| k.key().labels().any(|l| l.key() == key && l.value() == val);
            match v {
                metrics_util::debugging::DebugValue::Counter(c)
                    if k.key().name() == RECONCILE_MISMATCH
                        && labelled("venue", venue)
                        && labelled("kind", kind) =>
                {
                    Some(c)
                }
                _ => None,
            }
        })
        .unwrap_or(0)
}
