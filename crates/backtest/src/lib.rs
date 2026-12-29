//! Backtesting: cached kline loader, `BacktestProvider` (kline replay plus
//! paper broker), runner, and report.
//!
//! Replays the same `MarketEvent` stream live produces, through the shared
//! engine. The fill model's assumptions are documented, not hidden; backtest
//! P&L is model output, never a promise.

mod data;
mod dividends;
pub mod explain;
mod feed;
mod fees;
mod listing;
mod lookahead;
mod perp;
mod provider;
mod quality;
mod report;
mod restart;
mod runner;
pub mod source;
mod split;

pub use data::{
    BarSource, DataDir, DataError, Fallback, FetchSummary, HistorySource, Klines, fetch,
    fetch_bars, fetch_reference,
};
pub use dividends::{DividendList, parse_dividends, read_dividends};
pub use feed::KlineFeed;
pub use fees::{FeeKind, VenueFee};
pub use listing::{Delisting, cut_at_gaps, parse_splits, read_delistings, read_splits};
pub use lookahead::{
    BuildStrategy, LookaheadError, LookaheadReport, check_lookahead, check_lookahead_with_events,
};
pub use perp::{
    FundingHistory, FundingRate, PerpData, fetch_funding, fetch_marks, funding_events, mark_events,
};
pub use provider::{BacktestProvider, HedgeSetup, Opening, PaperConfig, PerpSetup};
pub use quality::{SuspectMove, suspect_moves};
pub use report::{
    CashInterest, EarnModel, MIN_CAGR_DAYS, MIN_VAR_DAYS, Relative, Report, RiskFree, TradeLine,
};
pub use restart::{RestartError, RestartReport, check_restart};
pub use runner::{BacktestError, run_backtest};
pub use source::{BarSourcing, DayCut, SourcedSeries};

#[cfg(test)]
pub(crate) mod test_support;
