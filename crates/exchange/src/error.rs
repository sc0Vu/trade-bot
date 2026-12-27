use bot_core::{InstrumentId, OrderId};
use thiserror::Error;

/// Failure at the venue boundary. Messages carry ids and rules, never money
/// values, so they are safe to log.
#[derive(Debug, Error)]
pub enum ExchangeError {
    #[error("instrument {0} is not served by this broker")]
    UnknownInstrument(InstrumentId),
    #[error("no open order {0}")]
    UnknownOrder(OrderId),
    #[error("order id {0} already in use")]
    DuplicateOrder(OrderId),
    /// The venue (or the paper broker standing in for it) refused the order.
    #[error("order rejected: {0}")]
    Rejected(&'static str),
    /// The market data feed failed; the engine stops rather than trade on a
    /// gap.
    #[error("market data feed failed: {0}")]
    Feed(String),
    /// HTTP or transport failure talking to a venue.
    #[error("venue request failed: {0}")]
    Http(String),
    /// The venue refused the request with its own error code (Binance
    /// `{"code":-2010,"msg":"..."}`). `msg` is the venue's text.
    #[error("venue error {code}: {msg}")]
    Venue { code: i64, msg: String },
    /// Credentials missing or unusable. Names the env var, never a value.
    #[error("credentials: {0}")]
    Credentials(String),
    /// The venue answered with something this client can't use. Fails
    /// loudly: a silently misparsed price is worse than no data.
    #[error("unexpected venue response: {0}")]
    Decode(String),
    /// A request can't be sent within the venue's rate limits (it alone
    /// exceeds a budget). A bug or misconfiguration, never waited out.
    #[error("rate limit: {0}")]
    RateLimited(String),
    /// The broker's books (database) failed. Trading on without a record
    /// of fills would lose them, so the run stops.
    #[error(transparent)]
    Storage(#[from] storage::StorageError),
    /// A persisted paper account can't be restored or kept (`[paper]
    /// persist`): its settings changed under open positions, or the saved
    /// state and the trade log disagree. The run doesn't start (or stops)
    /// rather than trade on books that tell two stories.
    #[error("paper books: {0}")]
    PaperBooks(String),
    /// A setting can't work with what the venue resolved (`[limits]
    /// account_max` over a whitelist with two quote assets): the run
    /// doesn't start.
    #[error("configuration: {0}")]
    Config(String),
}

/// Binance codes that refuse one order and say nothing about the account:
/// `-1013` filter failure, `-2010` new order rejected (e.g. insufficient
/// balance), `-2011` cancel rejected (e.g. order already closed).
///
/// USDⓈ-M futures add their own refusals of one order: `-2019` margin is
/// insufficient, `-2027` / `-2028` position too large for the leverage,
/// `-4164` notional below the minimum. Spot never returns them. A margin
/// change (`positionMargin`) refused: `-4049` not an isolated position,
/// `-4050` / `-4051` cross / isolated balance insufficient, `-4054` no
/// position, `-4055` amount not positive.
const BINANCE_ORDER_REJECTIONS: [i64; 12] = [
    -1013, -2010, -2011, -2019, -2027, -2028, -4164, -4049, -4050, -4051, -4054, -4055,
];

/// OKX codes (positive, five digits: no clash with Binance's negative
/// ones) that refuse one order or cancel and say nothing about the account
/// (docs, Error Code, read 2026-12-24): 50122 / 51020 / 51120 below the
/// minimum amount, 51005 / 51201 / 51202 / 51203 above a maximum, 51006 /
/// 51116 / 51137 / 51138 price outside the limit, 51008 / 51127 / 51131
/// insufficient balance, 51121 not a lot multiple, 51150 too many
/// decimals; cancel: 51400 already filled, cancelled or unknown, 51410
/// already being cancelled. Stops (algo orders): 51047 / 51049 stop-loss
/// trigger on the wrong side of its order price, 51250 / 51252 algo price
/// or amount out of range, 51278 / 51280 stop-loss trigger already through
/// the last price (buy below, sell above), 51416 cancel refused: already
/// triggered. Not here: 51149 (order timed out: placed or not unknown, the
/// run stops and reconcile decides), 51412 (means both "cancel timed out"
/// and "already triggered") and every 50xxx account, key, rate and system
/// code.
const OKX_ORDER_REJECTIONS: [i64; 25] = [
    50122, 51005, 51006, 51008, 51020, 51116, 51120, 51121, 51127, 51131, 51137, 51138, 51150,
    51201, 51202, 51203, 51400, 51410, 51047, 51049, 51250, 51252, 51278, 51280, 51416,
];

impl ExchangeError {
    /// True when the venue refused this one order or cancel and the next
    /// one may well succeed, so the engine records it and keeps running.
    ///
    /// Everything else stops the run. Bad keys, IP bans and missing
    /// permissions (`-2015`), clock skew, rate limits and decode failures
    /// would refuse every later order too, and a run that keeps going
    /// looks healthy while trading nothing. A transport failure on submit
    /// is fatal as well: the order may have reached the venue, and a
    /// guessed state is worse than a stop.
    pub fn is_order_rejection(&self) -> bool {
        match self {
            Self::Rejected(_) | Self::UnknownOrder(_) | Self::UnknownInstrument(_) => true,
            Self::Venue { code, .. } => {
                BINANCE_ORDER_REJECTIONS.contains(code) || OKX_ORDER_REJECTIONS.contains(code)
            }
            Self::DuplicateOrder(_)
            | Self::Feed(_)
            | Self::Http(_)
            | Self::Credentials(_)
            | Self::Decode(_)
            | Self::RateLimited(_)
            | Self::Storage(_)
            | Self::PaperBooks(_)
            | Self::Config(_) => false,
        }
    }
}

/// Refuses a reduce-only order that wouldn't reduce the position `held`
/// (signed base units): a buy needs a short at least its size, a sell a
/// long at least its size. Ordinary orders pass. Every broker calls it, so
/// paper and live refuse alike (invariant 3); on spot it refuses every
/// reduce-only buy and lets a sell of what's held through.
pub(crate) fn check_reduce_only(
    held: rust_decimal::Decimal,
    new: &bot_core::Order,
) -> Result<(), ExchangeError> {
    if !new.reduce_only() {
        return Ok(());
    }
    let qty = match new.size {
        bot_core::Size::Base(q) => q.get(),
        bot_core::Size::Quote(_) => {
            return Err(ExchangeError::Rejected(
                "a reduce-only order is sized in base units",
            ));
        }
    };
    let room = match new.side {
        bot_core::Side::Buy => -held,
        bot_core::Side::Sell => held,
    };
    if qty > room {
        return Err(ExchangeError::Rejected(
            "reduce-only order would not reduce the position",
        ));
    }
    Ok(())
}

/// eToro's CFD rules for an order on a `Cfd` instrument holding `held`
/// (signed units): never past flat in one order (a short is a CFD, a long
/// a real asset: a flip is a close, then an open), and only market orders
/// on the short side (a sell from flat or short, a buy while short). The
/// eToro broker and the CFD paper broker both call it (invariant 3).
pub(crate) fn check_cfd_order(
    held: rust_decimal::Decimal,
    new: &bot_core::Order,
) -> Result<(), ExchangeError> {
    use bot_core::{OrderKind, Side, Size};
    let zero = rust_decimal::Decimal::ZERO;
    if let Size::Base(q) = new.size {
        let past = match new.side {
            Side::Sell => held > zero && q.get() > held,
            Side::Buy => held < zero && q.get() > -held,
        };
        if past {
            return Err(ExchangeError::Rejected(
                "an order past flat: close the position, then open the other side",
            ));
        }
    }
    let short_side = match new.side {
        Side::Sell => held <= zero,
        Side::Buy => held < zero,
    };
    if !short_side {
        return Ok(());
    }
    if new.kind != OrderKind::Market {
        return Err(ExchangeError::Rejected(
            "eToro CFD shorts take market orders only",
        ));
    }
    if !matches!(new.size, Size::Base(_)) {
        return Err(ExchangeError::Rejected("a CFD short is sized in units"));
    }
    Ok(())
}

/// Refuses `new` if one more open order on its instrument would pass the
/// venue's caps (`Instrument::check_open_count`). `open` is the broker's own
/// working orders, any instrument; ones it is cancelling don't count (the
/// cancel has been acknowledged). Both brokers call it, so paper and live
/// refuse alike (invariant 3).
pub(crate) fn check_open_count<'a>(
    inst: &bot_core::Instrument,
    open: impl Iterator<Item = &'a bot_core::Order>,
    new: &bot_core::Order,
) -> Result<(), ExchangeError> {
    let is_stop = |o: &bot_core::Order| {
        matches!(
            o.kind,
            bot_core::OrderKind::StopMarket { .. } | bot_core::OrderKind::StopLimit { .. }
        )
    };
    let (mut n, mut stops) = (0, 0);
    for o in open.filter(|o| o.instrument == new.instrument) {
        n += 1;
        stops += usize::from(is_stop(o));
    }
    inst.check_open_count(n, stops, is_stop(new))
        .map_err(|e| match e {
            bot_core::FilterError::TooManyOpenStops => {
                ExchangeError::Rejected("too many open stop orders on the instrument")
            }
            _ => ExchangeError::Rejected("too many open orders on the instrument"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn venue(code: i64) -> ExchangeError {
        ExchangeError::Venue {
            code,
            msg: String::new(),
        }
    }

    #[test]
    fn order_level_refusals_are_rejections() {
        assert!(ExchangeError::Rejected("sell exceeds holding").is_order_rejection());
        assert!(venue(-1013).is_order_rejection());
        assert!(venue(-2010).is_order_rejection());
        assert!(venue(-2011).is_order_rejection());
    }

    #[test]
    fn account_and_transport_failures_are_fatal() {
        // -2015 bad key/IP/permission, -2014 bad key format, -1022 bad
        // signature, -1021 clock skew, -1003 rate limit.
        for code in [-2015, -2014, -1022, -1021, -1003] {
            assert!(!venue(code).is_order_rejection(), "{code}");
        }
        assert!(!ExchangeError::Http("timeout".into()).is_order_rejection());
        assert!(!ExchangeError::Credentials("BINANCE_API_KEY".into()).is_order_rejection());
        assert!(!ExchangeError::Decode("bad".into()).is_order_rejection());
    }

    /// OKX: an order's own refusals go on; key, rate, system codes and an
    /// order that timed out (placed or not unknown) stop the run.
    #[test]
    fn okx_order_refusals_are_rejections_account_codes_are_not() {
        for code in [51008, 51020, 51121, 51400, 51278, 51280, 51416] {
            assert!(venue(code).is_order_rejection(), "{code}");
        }
        for code in [50011, 50101, 50102, 50113, 50119, 51149, 51412, 51001, 1] {
            assert!(!venue(code).is_order_rejection(), "{code}");
        }
    }
}
