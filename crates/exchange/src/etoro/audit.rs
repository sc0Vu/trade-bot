//! The eToro half of the book audit (`crate::audit`): the account's real
//! positions against the books, position by position.
//!
//! eToro is a broker of positions, and the books record every fill under
//! the position it opened or closed (`open-<order>-<position>`,
//! `close-<order>-<position>`), so the books' units per position are
//! Σ opened − Σ closed, comparable one to one with the account's open
//! positions (`.../pnl`, real 1x only, as the broker reads them). A
//! position in the books but not in the account was closed outside the
//! bot; one in the account but not in the books was opened outside it (or
//! a split changed its units).
//!
//! Closes: each position the books closed whole must be in eToro's trade
//! history (`.../trade[/demo]/history?minDate=`, from the day before the
//! oldest stored close, every page; eToro keeps a year, so older closes
//! are a note) with the units the books closed; a close price that differs is a
//! note (the books keep the stream's average price when they saw it). One
//! read of the portfolio, one of the history; nothing written.
//!
//! A partial close splits the position: eToro closes the deducted units
//! as a new child position and the parent keeps the rest, and the close
//! order names the child, so the books record that close under the
//! child's id. The audit counts it against the parent: the child's
//! history row names its parent (`parentPositionId`), or (seen on demo
//! 2026-12-14, `parentPositionId` 0) shares the opening order (`orderId`)
//! the books recorded the parent's open under (`open-<order>-<parent>`).
//!
//! A split multiplies the holding, not the stored trades: a trade stamped
//! before a stored split counts × its ratio in the units per position
//! (`split_scaled`), as the books' holding does. Close units compared
//! with the trade history stay as eToro reported them.
//!
//! Around a split eToro changes the units at a moment of its own, the
//! books at the split's time: a position whose books and account units
//! differ by exactly a split's ratio (either way), within 7 days of the
//! split's time, is a note, not an error, the window the running bot's
//! account check waits through (`broker::split_in_flight`). The splits
//! considered are the books' and the run's list (`listed`: one the books
//! haven't booked yet may already show in the account).
//!
//! Close fees can't be checked: only the private feed reports one. The
//! trade history's `fees` is 0 and its `netProfit` is the price gain
//! alone, rounded to the cent (20 demo closes, 2026-12-03). A close the
//! books booked with fee 0 (the feed was down; the broker warned) is a
//! note, so the understated cost is visible.

use super::broker::{EtoroApi, parse_positions, trade_history};
use super::client::Pool;
use crate::ExchangeError;
use crate::audit::Finding;
use bot_core::{Fee, Instrument, InstrumentId, Position, Side, Split, Timestamp};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use storage::LoggedTrade;

/// Checks each of `instruments` (with its eToro id) against the account
/// (module docs); `splits` = the books' (`AuditLog::all_splits`), `listed`
/// = the splits a run knows (for the grace around one; may overlap).
pub async fn positions(
    api: &dyn EtoroApi,
    instruments: &[(Instrument, i64)],
    trades: &[LoggedTrade],
    holdings: &[Position],
    splits: &[Split],
    listed: &[Split],
) -> Result<Vec<Finding>, ExchangeError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    positions_at(api, instruments, trades, holdings, splits, listed, now).await
}

/// `qty` of a stored trade of `instrument` stamped `ts`, on the books'
/// current scale: × the ratio of each of `splits` on it at a later time
/// (a stored trade's units are on the scale of its time; the split
/// multiplied the holding, not the trade).
pub(crate) fn split_scaled(
    qty: Decimal,
    instrument: &InstrumentId,
    ts: Timestamp,
    splits: &[Split],
) -> Decimal {
    splits
        .iter()
        .filter(|s| s.instrument == *instrument && ts < s.at)
        .fold(qty, |q, s| q * s.ratio)
}

/// [`positions`] as of `now_ms` (eToro's history window ends there).
async fn positions_at(
    api: &dyn EtoroApi,
    instruments: &[(Instrument, i64)],
    trades: &[LoggedTrade],
    holdings: &[Position],
    splits: &[Split],
    listed: &[Split],
    now_ms: i64,
) -> Result<Vec<Finding>, ExchangeError> {
    let known: Vec<Split> = splits
        .iter()
        .chain(listed.iter().filter(|s| !splits.contains(s)))
        .cloned()
        .collect();
    let body = api
        .get(
            Pool::Info,
            &api.account().path(
                "/api/v1/trading/info/real/pnl",
                "/api/v1/trading/info/demo/pnl",
            ),
        )
        .await?;
    let account = parse_positions(&body, super::broker::cfd_run(instruments))?;
    let ours: Vec<&LoggedTrade> = trades
        .iter()
        .filter(|t| instruments.iter().any(|(i, _)| i.id == t.fill.instrument))
        .collect();
    let history = match ours
        .iter()
        .filter(|t| t.venue_trade_id.is_some() && !is_open_trade(t.venue_trade_id.as_deref()))
        .map(|t| t.fill.ts.as_millis())
        .min()
    {
        Some(oldest) => parse_history(&trade_history(api, oldest - 86_400_000, now_ms).await?)?,
        None => Vec::new(),
    };
    // Closes before eToro's history window (a day's margin: `minDate` is
    // a day) can't be checked against it.
    let cutoff = now_ms - super::broker::HISTORY_WINDOW_MS + 86_400_000;
    let mut out = Vec::new();
    for (inst, etoro_id) in instruments {
        let id = Some(&inst.id);
        let parent = parents(
            trades
                .iter()
                .filter(|t| t.fill.instrument == inst.id)
                .filter_map(|t| t.venue_trade_id.as_deref()),
            &history,
        );
        let owner = |pid: i64| parent.get(&pid).copied().unwrap_or(pid);
        let mut books: BTreeMap<i64, Decimal> = BTreeMap::new();
        let mut closes: BTreeMap<i64, Vec<&LoggedTrade>> = BTreeMap::new();
        for t in trades.iter().filter(|t| t.fill.instrument == inst.id) {
            let Some(v) = &t.venue_trade_id else {
                continue; // a paper fill
            };
            let Some(position) = position_of(v) else {
                out.push(Finding::error(
                    id,
                    format!("trade #{} has an unreadable eToro id {v:?}", t.id),
                ));
                continue;
            };
            let position = owner(position);
            // Signed, as the holding: a long opens with a buy, a CFD short
            // with a sell; its close is the other side.
            let units = books.entry(position).or_default();
            let qty = split_scaled(t.fill.qty.get(), &inst.id, t.fill.ts, splits);
            match t.fill.side {
                Side::Buy => *units += qty,
                Side::Sell => *units -= qty,
            }
            if !is_open_trade(Some(v)) {
                closes.entry(position).or_default().push(t);
            }
        }
        let venue: BTreeMap<i64, Decimal> = account
            .iter()
            .filter(|p| p.etoro_id == *etoro_id)
            .map(|p| (p.position_id, p.signed_units()))
            .collect();

        let mut matched = 0;
        for (pid, units) in &books {
            match (units.is_zero(), venue.get(pid)) {
                (true, None) => {} // opened and closed: done
                (true, Some(v)) => out.push(Finding::error(
                    id,
                    format!(
                        "position {pid}: the books closed it, the account still holds {}",
                        v.normalize()
                    ),
                )),
                (false, None) => out.push(Finding::error(
                    id,
                    format!(
                        "position {pid}: the books hold {}, the account doesn't have it: \
                         closed outside the bot",
                        units.normalize()
                    ),
                )),
                (false, Some(v)) if v == units => matched += 1,
                (false, Some(v)) => match super::broker::split_in_flight(
                    &inst.id,
                    *units,
                    *v,
                    &known,
                    Timestamp::from_millis(now_ms),
                ) {
                    Some(s) => out.push(Finding::note(
                        id,
                        format!(
                            "position {pid}: the books hold {}, the account {}: off by the \
                             {} split at {} ms, which eToro (or the books) hasn't applied \
                             yet; within 7 days of it",
                            units.normalize(),
                            v.normalize(),
                            s.ratio.normalize(),
                            s.at.as_millis()
                        ),
                    )),
                    None => out.push(Finding::error(
                        id,
                        format!(
                            "position {pid}: the books hold {}, the account {}: a split or \
                             a partial close outside the bot",
                            units.normalize(),
                            v.normalize()
                        ),
                    )),
                },
            }
        }
        let outside: Vec<String> = venue
            .iter()
            .filter(|(pid, _)| !books.contains_key(pid))
            .map(|(pid, u)| format!("{pid} ({})", u.normalize()))
            .collect();
        if !outside.is_empty() {
            out.push(Finding::error(
                id,
                format!(
                    "the account holds position(s) the books never opened: {}; the bot \
                     needs its symbols to itself (a sell closes the oldest positions)",
                    outside.join(", ")
                ),
            ));
        }
        let held = holdings
            .iter()
            .find(|p| p.instrument() == &inst.id)
            .map_or(Decimal::ZERO, |p| p.qty().get());
        let by_position: Decimal = books.values().sum();
        if held != by_position {
            out.push(Finding::error(
                id,
                format!(
                    "the holding ({}) isn't the sum of the books' positions ({})",
                    held.normalize(),
                    by_position.normalize()
                ),
            ));
        }
        let total: Decimal = venue.values().sum();
        out.push(Finding::ok(
            id,
            format!(
                "{matched} open position(s) match the account (books {}, account {})",
                held.normalize(),
                total.normalize()
            ),
        ));

        let mut closed_ok = 0;
        let mut too_old = 0;
        for (pid, fills) in &closes {
            if !books.get(pid).is_some_and(Decimal::is_zero) {
                continue; // partly closed, still open: the portfolio check covers it
            }
            if fills.iter().all(|t| t.fill.ts.as_millis() < cutoff) {
                too_old += 1;
                continue;
            }
            let rows: Vec<&HistoryRow> = history
                .iter()
                .filter(|r| owner(r.position_id) == *pid)
                .collect();
            let books_units: Decimal = fills.iter().map(|t| t.fill.qty.get()).sum();
            let their_units: Decimal = rows.iter().map(|r| r.units).sum();
            if rows.is_empty() {
                out.push(Finding::error(
                    id,
                    format!(
                        "position {pid}: closed in the books ({}), not in eToro's trade history",
                        books_units.normalize()
                    ),
                ));
            } else if their_units != books_units {
                out.push(Finding::error(
                    id,
                    format!(
                        "position {pid}: the books closed {}, eToro's history {}",
                        books_units.normalize(),
                        their_units.normalize()
                    ),
                ));
            } else {
                closed_ok += 1;
                if let ([t], [r]) = (fills.as_slice(), rows.as_slice())
                    && t.fill.price.get() != r.close_rate
                {
                    out.push(Finding::note(
                        id,
                        format!(
                            "position {pid}: close price in the books {}, eToro's history {}",
                            t.fill.price.get().normalize(),
                            r.close_rate.normalize()
                        ),
                    ));
                }
            }
        }
        let unpriced: Vec<String> = closes
            .iter()
            .flat_map(|(pid, fills)| fills.iter().map(move |t| (pid, t)))
            .filter(|(_, t)| matches!(t.fill.fee, Fee::Quote(f) if f.get().is_zero()))
            .map(|(pid, _)| pid.to_string())
            .collect();
        if !unpriced.is_empty() {
            out.push(Finding::note(
                id,
                format!(
                    "{} close(s) booked with fee 0 (position {}): the private feed missed \
                     them and eToro's records don't give a close fee; realized P&L is \
                     overstated by that fee",
                    unpriced.len(),
                    unpriced.join(", ")
                ),
            ));
        }
        if too_old > 0 {
            out.push(Finding::note(
                id,
                format!(
                    "{too_old} closed position(s) older than eToro's trade history (1 year) \
                     not checked"
                ),
            ));
        }
        if closed_ok > 0 {
            out.push(Finding::ok(
                id,
                format!("{closed_ok} closed position(s) match eToro's trade history"),
            ));
        }
    }
    Ok(out)
}

/// Child → parent for the partial closes in `history` (module docs):
/// each row whose position the books never opened, linked by
/// `parentPositionId` to an opened one, else by its opening order to the
/// one position the books opened under that order. `venue_ids` = the
/// instrument's stored eToro ids.
pub(crate) fn parents<'a>(
    venue_ids: impl Iterator<Item = &'a str>,
    history: &[HistoryRow],
) -> BTreeMap<i64, i64> {
    let mut by_order: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for v in venue_ids {
        if let Some((order, pid)) = open_of(v) {
            by_order.entry(order).or_default().push(pid);
        }
    }
    let opened = |pid: i64| by_order.values().any(|ps| ps.contains(&pid));
    history
        .iter()
        .filter(|r| !opened(r.position_id))
        .filter_map(|r| {
            let parent = if r.parent_position_id != 0 && opened(r.parent_position_id) {
                r.parent_position_id
            } else {
                match by_order.get(&r.order_id).map(Vec::as_slice) {
                    Some([only]) => *only,
                    _ => return None,
                }
            };
            Some((r.position_id, parent))
        })
        .collect()
}

/// One closed position in eToro's trade history.
pub(crate) struct HistoryRow {
    position_id: i64,
    parent_position_id: i64,
    /// The order that opened the position (a child keeps its parent's).
    order_id: i64,
    units: Decimal,
    close_rate: Decimal,
}

/// The trade history's rows (numbers read exactly, never through `f64`).
pub(crate) fn parse_history(body: &str) -> Result<Vec<HistoryRow>, ExchangeError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        position_id: i64,
        #[serde(default)]
        parent_position_id: i64,
        #[serde(default)]
        order_id: i64,
        #[serde(borrow)]
        units: &'a serde_json::value::RawValue,
        #[serde(borrow)]
        close_rate: &'a serde_json::value::RawValue,
    }
    let rows: Vec<Row> = serde_json::from_str(body)
        .map_err(|e| ExchangeError::Decode(format!("trade history: {e}")))?;
    rows.into_iter()
        .map(|r| {
            Ok(HistoryRow {
                position_id: r.position_id,
                parent_position_id: r.parent_position_id,
                order_id: r.order_id,
                units: crate::max::public::raw_decimal(r.units, "units")?,
                close_rate: crate::max::public::raw_decimal(r.close_rate, "closeRate")?,
            })
        })
        .collect()
}

/// The opening order and position of a stored open, `open-<order>-<position>`.
fn open_of(venue_id: &str) -> Option<(i64, i64)> {
    let (order, pid) = venue_id.strip_prefix("open-")?.rsplit_once('-')?;
    Some((order.parse().ok()?, pid.parse().ok()?))
}

/// The position a stored eToro fill belongs to: the last `-` field of
/// `open-<order>-<position>` / `close-<order>-<position>`.
/// Whether a stored trade opened its position (`open-…`) rather than
/// closed part of it: what decides + or − in per-position units, since a
/// CFD short opens with a sell and closes with a buy.
pub(crate) fn is_open_trade(venue_id: Option<&str>) -> bool {
    venue_id.is_some_and(|v| v.starts_with("open-"))
}

pub(crate) fn position_of(venue_id: &str) -> Option<i64> {
    let rest = venue_id
        .strip_prefix("open-")
        .or_else(|| venue_id.strip_prefix("close-"))?;
    let (_, pid) = rest.rsplit_once('-')?;
    pid.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::Level;
    use crate::etoro::client::{Account, Reply};
    use crate::test_db::TempDb;
    use bot_core::{
        Asset, AssetClass, Fee, Fill, FillSpec, InstrumentSpec, Liquidity, Notional, OrderId,
        Price, Qty, Timestamp,
    };
    use rust_decimal_macros::dec;
    use storage::{AuditLog, HoldingRepository, Ledger};

    /// The audit's clock: just after the fixtures' fills (1 ms).
    const NOW: i64 = 1_000_000;

    /// The portfolio, and the trade history (`None`: must not be asked).
    struct Pnl(String, Option<String>);

    #[async_trait::async_trait]
    impl EtoroApi for Pnl {
        fn account(&self) -> Account {
            Account::Demo
        }
        async fn get(&self, _: Pool, path: &str) -> Result<String, ExchangeError> {
            if path.starts_with("/api/v1/trading/info/trade/demo/history?minDate=") {
                return Ok(self.1.clone().expect("history not expected"));
            }
            assert_eq!(path, "/api/v1/trading/info/demo/pnl");
            Ok(self.0.clone())
        }
        async fn post(
            &self,
            _: Pool,
            _: &str,
            _: serde_json::Value,
        ) -> Result<Reply, ExchangeError> {
            unreachable!("an audit writes nothing")
        }
        async fn delete(&self, _: Pool, _: &str) -> Result<Reply, ExchangeError> {
            unreachable!("an audit writes nothing")
        }
        async fn patch(
            &self,
            _: Pool,
            _: &str,
            _: serde_json::Value,
        ) -> Result<Reply, ExchangeError> {
            unreachable!("an audit writes nothing")
        }
    }

    fn btc() -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "etoro:BTC".parse().unwrap(),
            class: AssetClass::Spot,
            base: Asset::new("BTC").unwrap(),
            quote: Asset::new("USD").unwrap(),
            tick_size: Price::new(dec!(0.00000001)),
            lot_size: Qty::new(dec!(0.000001)),
            min_qty: Qty::new(dec!(0.000001)),
            min_notional: Notional::new(dec!(10)),
            max_open_orders: None,
            max_open_stops: None,
            price_band: None,
        })
        .unwrap()
    }

    fn fill(side: Side, qty: rust_decimal::Decimal) -> Fill {
        Fill::new(FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: btc().id.clone(),
            side,
            qty: Qty::new(qty),
            price: Price::new(dec!(60000)),
            fee: Fee::Quote(Notional::ZERO),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(1),
        })
        .unwrap()
    }

    fn pos(id: i64, units: &str) -> String {
        format!(
            r#"{{"positionID":{id},"openDateTime":"2026-11-17T18:18:57.373Z","instrumentID":100000,"leverage":1,"units":{units},"settlementTypeID":1}}"#
        )
    }

    /// Books: position 1 opened 0.0003 then closed whole; position 2
    /// opened 0.0004, partly closed 0.0001 → 0.0003; position 3 opened
    /// 0.0002. Account: 2 at 0.0003 (match), 3 at 0.00025 (differs), 4 at
    /// 0.001 (not the books'), plus a 2x position 5 that isn't a real asset
    /// (ignored). Holding 0.0005 = 0.0003 + 0.0002.
    #[tokio::test]
    async fn positions_are_matched_one_by_one() {
        let db = TempDb::new().await;
        let s = &db.store;
        let inst = btc();
        for (side, qty, venue) in [
            (Side::Buy, dec!(0.0003), "open-10-1"),
            (Side::Sell, dec!(0.0003), "close-11-1"),
            (Side::Buy, dec!(0.0004), "open-12-2"),
            (Side::Sell, dec!(0.0001), "close-13-2"),
            (Side::Buy, dec!(0.0002), "open-14-3"),
        ] {
            s.record_venue_fill(&fill(side, qty), &inst, venue, "tb1-o-1")
                .await
                .unwrap();
        }
        let pnl = format!(
            r#"{{"clientPortfolio":{{"positions":[{},{},{},{}],"credit":1}}}}"#,
            pos(2, "0.0003"),
            pos(3, "0.00025"),
            pos(4, "0.001"),
            r#"{"positionID":5,"openDateTime":"2026-11-17T18:18:57.373Z","instrumentID":100000,"leverage":2,"units":1,"settlementTypeID":0}"#
        );
        let found = positions_at(
            &Pnl(
                pnl,
                Some(r#"[{"positionId":1,"parentPositionId":0,"units":0.0003,"closeRate":60000.5,"closeTimestamp":"2026-11-18T12:28:33.1Z"}]"#.into()),
            ),
            &[(inst, 100000)],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &[],
            &[],
            NOW,
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        let has = |level: Level, text: &str| {
            found
                .iter()
                .any(|f| f.level == level && f.text.contains(text))
        };
        assert!(
            has(
                Level::Error,
                "position 3: the books hold 0.0002, the account 0.00025"
            ),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Error,
                "position(s) the books never opened: 4 (0.001)"
            ),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Ok,
                "1 open position(s) match the account (books 0.0005, account 0.00155)"
            ),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Ok,
                "1 closed position(s) match eToro's trade history"
            ),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Note,
                "position 1: close price in the books 60000, eToro's history 60000.5"
            ),
            "{lines:#?}"
        );
        assert!(
            has(Level::Note, "2 close(s) booked with fee 0 (position 1, 2)"),
            "{lines:#?}"
        );
        assert_eq!(found.len(), 6, "{lines:#?}");
    }

    /// A CFD run's books (the 2026-12-17 demo smoke, scaled): position 1
    /// a real long opened and closed; position 2 a CFD short, opened by a
    /// sell of 0.06. Account: the short (settlementTypeID 0, isBuy false).
    /// Signed both sides → matched, holding −0.06 = Σ positions.
    #[tokio::test]
    async fn a_cfd_short_is_matched_signed() {
        let db = TempDb::new().await;
        let s = &db.store;
        let inst = crate::etoro::cfd_paper::as_cfd(&btc()).unwrap();
        for (side, qty, venue) in [
            (Side::Buy, dec!(0.06), "open-10-1"),
            (Side::Sell, dec!(0.06), "close-11-1"),
            (Side::Sell, dec!(0.06), "open-12-2"),
        ] {
            s.record_venue_fill(&fill(side, qty), &inst, venue, "tb1-o-1")
                .await
                .unwrap();
        }
        let pnl = r#"{"clientPortfolio":{"positions":[{"positionID":2,"openDateTime":"2026-11-17T18:18:57.373Z","instrumentID":100000,"isBuy":false,"leverage":1,"units":0.06,"settlementTypeID":0}],"credit":1}}"#;
        let found = positions_at(
            &Pnl(
                pnl.into(),
                Some(r#"[{"positionId":1,"parentPositionId":0,"units":0.06,"closeRate":60000,"closeTimestamp":"2026-11-18T12:28:33.1Z"}]"#.into()),
            ),
            &[(inst, 100000)],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &[],
            &[],
            NOW,
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        assert!(!found.iter().any(|f| f.level == Level::Error), "{lines:#?}");
        assert!(
            found.iter().any(|f| f.level == Level::Ok
                && f.text
                    .contains("1 open position(s) match the account (books -0.06, account -0.06)")),
            "{lines:#?}"
        );
    }

    /// Books still hold position 7; the account closed it. And the stored
    /// holding is edited away from the positions' sum.
    #[tokio::test]
    async fn closed_outside_and_edited_holding() {
        let db = TempDb::new().await;
        let s = &db.store;
        let inst = btc();
        s.record_venue_fill(&fill(Side::Buy, dec!(0.0003)), &inst, "open-1-7", "tb1-o-1")
            .await
            .unwrap();
        s.upsert_holding(
            &Position::from_parts(
                inst.id.clone(),
                Qty::new(dec!(0.0009)),
                Notional::new(dec!(18)),
                Notional::ZERO,
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let found = positions_at(
            &Pnl(
                r#"{"clientPortfolio":{"positions":[],"credit":1}}"#.into(),
                None,
            ),
            &[(inst, 100000)],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &[],
            &[],
            NOW,
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        let has = |level: Level, text: &str| {
            found
                .iter()
                .any(|f| f.level == level && f.text.contains(text))
        };
        assert!(
            has(
                Level::Error,
                "position 7: the books hold 0.0003, the account doesn't have it"
            ),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Error,
                "the holding (0.0009) isn't the sum of the books' positions (0.0003)"
            ),
            "{lines:#?}"
        );
    }

    /// Position 8: opened 0.0004, closed in two fills (0.0001 + 0.0003);
    /// eToro lists the partial close as child 99 (`parentPositionId` 8,
    /// 0.0001) and the rest under 8 (0.0003): match. Position 9 (0.0002)
    /// closed in the books but missing from the history: error. Real
    /// demo row shape (2026-12-03), trimmed.
    #[tokio::test]
    async fn closes_against_trade_history() {
        let db = TempDb::new().await;
        let s = &db.store;
        let inst = btc();
        for (side, qty, venue) in [
            (Side::Buy, dec!(0.0004), "open-10-8"),
            (Side::Sell, dec!(0.0001), "close-20-8"),
            (Side::Sell, dec!(0.0003), "close-21-8"),
            (Side::Buy, dec!(0.0002), "open-11-9"),
            (Side::Sell, dec!(0.0002), "close-22-9"),
        ] {
            s.record_venue_fill(&fill(side, qty), &inst, venue, "tb1-o-1")
                .await
                .unwrap();
        }
        let history = r#"[
            {"netProfit":-0.2,"closeRate":60000,"closeTimestamp":"2026-11-24T10:14:53.847Z","positionId":99,"instrumentId":100000,"isBuy":true,"leverage":1,"orderId":1,"parentPositionId":8,"fees":0.0,"units":0.0001},
            {"netProfit":-0.2,"closeRate":60000,"closeTimestamp":"2026-11-24T10:15:53.847Z","positionId":8,"instrumentId":100000,"isBuy":true,"leverage":1,"orderId":1,"parentPositionId":0,"fees":0.0,"units":0.0003}]"#;
        let found = positions_at(
            &Pnl(
                r#"{"clientPortfolio":{"positions":[],"credit":1}}"#.into(),
                Some(history.into()),
            ),
            &[(inst, 100000)],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &[],
            &[],
            NOW,
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        let has = |level: Level, text: &str| {
            found
                .iter()
                .any(|f| f.level == level && f.text.contains(text))
        };
        assert!(
            has(
                Level::Error,
                "position 9: closed in the books (0.0002), not in eToro's trade history"
            ),
            "{lines:#?}"
        );
        assert!(has(Level::Ok, "1 closed position(s) match"), "{lines:#?}");
        assert!(
            has(
                Level::Note,
                "3 close(s) booked with fee 0 (position 8, 8, 9)"
            ),
            "{lines:#?}"
        );
        assert_eq!(found.len(), 4, "{lines:#?}");

        // A year and more later, eToro's history no longer reaches those
        // closes: noted as unchecked, not reported missing.
        let later = positions_at(
            &Pnl(
                r#"{"clientPortfolio":{"positions":[],"credit":1}}"#.into(),
                Some("[]".into()),
            ),
            &[(btc(), 100000)],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &[],
            &[],
            NOW + 400 * 86_400_000,
        )
        .await
        .unwrap();
        let lines: Vec<String> = later.iter().map(|f| f.to_string()).collect();
        assert!(
            later.iter().any(|f| f.level == Level::Note
                && f.text
                    .contains("2 closed position(s) older than eToro's trade history")),
            "{lines:#?}"
        );
        assert!(later.iter().all(|f| f.level != Level::Error), "{lines:#?}");
    }

    /// Position 8 opened 0.0004 (ts 1), then a 2-for-1 split at ts 10
    /// (holding 0.0008), then 0.0002 closed by the bot (ts 20, new
    /// scale). Per position: 0.0004 × 2 − 0.0002 = 0.0006 = the account's
    /// position and the holding; unscaled it would read 0.0002.
    #[tokio::test]
    async fn units_before_a_split_count_on_the_new_scale() {
        let db = TempDb::new().await;
        let s = &db.store;
        let inst = btc();
        s.record_venue_fill(
            &fill(Side::Buy, dec!(0.0004)),
            &inst,
            "open-10-8",
            "tb1-o-1",
        )
        .await
        .unwrap();
        let split = Split::new(bot_core::SplitSpec {
            instrument: inst.id.clone(),
            ratio: dec!(2),
            at: Timestamp::from_millis(10),
        })
        .unwrap();
        s.record_split(&split).await.unwrap().unwrap();
        let close = Fill::new(FillSpec {
            ts: Timestamp::from_millis(20),
            ..fill(Side::Sell, dec!(0.0002)).into()
        })
        .unwrap();
        s.record_venue_fill(&close, &inst, "close-20-8", "tb1-o-2")
            .await
            .unwrap();
        let found = positions_at(
            &Pnl(
                format!(
                    r#"{{"clientPortfolio":{{"positions":[{}],"credit":1}}}}"#,
                    pos(8, "0.0006")
                ),
                Some("[]".into()),
            ),
            &[(inst, 100000)],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &s.all_splits().await.unwrap(),
            &[],
            NOW,
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        assert!(found.iter().all(|f| f.level != Level::Error), "{lines:#?}");
        assert!(
            found.iter().any(|f| f
                .text
                .contains("1 open position(s) match the account (books 0.0006")),
            "{lines:#?}"
        );
    }

    /// Position 8 bought 0.0004 (ts 1), a 2-for-1 split at ts 10. The
    /// books booked it (0.0008), the account still shows 0.0004: within 7
    /// days of the split (now = 1,000,000 ms) the gap of exactly × 2 is a
    /// note, as the running bot's account check waits; 8 days on, an
    /// error. The other way (the split listed but not booked, the account
    /// already at 0.0008, books 0.0004) is the same note. Off by anything
    /// else (0.0005) stays an error inside the window.
    #[tokio::test]
    async fn a_split_etoro_has_not_applied_yet_is_a_note_for_7_days() {
        let db = TempDb::new().await;
        let s = &db.store;
        let inst = btc();
        s.record_venue_fill(
            &fill(Side::Buy, dec!(0.0004)),
            &inst,
            "open-10-8",
            "tb1-o-1",
        )
        .await
        .unwrap();
        let split = Split::new(bot_core::SplitSpec {
            instrument: inst.id.clone(),
            ratio: dec!(2),
            at: Timestamp::from_millis(10),
        })
        .unwrap();
        let account = |units: &str| {
            Pnl(
                format!(
                    r#"{{"clientPortfolio":{{"positions":[{}],"credit":1}}}}"#,
                    pos(8, units)
                ),
                None,
            )
        };
        let trades = s.all_trades().await.unwrap();
        let instruments = [(inst.clone(), 100000)];
        let audit =
            |api: Pnl, holdings: Vec<Position>, stored: Vec<Split>, listed: Vec<Split>, now| {
                let trades = trades.clone();
                let instruments = instruments.clone();
                async move {
                    positions_at(
                        &api,
                        &instruments,
                        &trades,
                        &holdings,
                        &stored,
                        &listed,
                        now,
                    )
                    .await
                    .unwrap()
                }
            };
        let errors = |f: &[Finding]| f.iter().filter(|f| f.level == Level::Error).count();
        let waiting = |f: &[Finding]| {
            f.iter().any(|f| {
                f.level == Level::Note
                    && (f
                        .text
                        .contains("position 8: the books hold 0.0004, the account 0.0008")
                        || f.text
                            .contains("position 8: the books hold 0.0008, the account 0.0004"))
                    && f.text.contains("off by the 2 split at 10 ms")
            })
        };

        // Not booked, listed; eToro already adjusted.
        let unbooked = s.list_holdings().await.unwrap();
        let f = audit(
            account("0.0008"),
            unbooked.clone(),
            vec![],
            vec![split.clone()],
            NOW,
        )
        .await;
        assert!(errors(&f) == 0 && waiting(&f), "{f:#?}");
        // Without the list it is a plain mismatch.
        let f = audit(account("0.0008"), unbooked, vec![], vec![], NOW).await;
        assert_eq!(errors(&f), 1, "{f:#?}");

        // Booked; eToro not yet.
        s.record_split(&split).await.unwrap().unwrap();
        let booked = s.list_holdings().await.unwrap();
        let stored = s.all_splits().await.unwrap();
        let f = audit(
            account("0.0004"),
            booked.clone(),
            stored.clone(),
            vec![split.clone()],
            NOW,
        )
        .await;
        assert!(errors(&f) == 0 && waiting(&f), "{f:#?}");
        let later = 10 + 8 * 86_400_000;
        let f = audit(
            account("0.0004"),
            booked.clone(),
            stored.clone(),
            vec![],
            later,
        )
        .await;
        assert_eq!(errors(&f), 1, "{f:#?}");
        assert!(!waiting(&f), "{f:#?}");
        let f = audit(account("0.0005"), booked, stored, vec![], NOW).await;
        assert_eq!(errors(&f), 1, "{f:#?}");
    }

    /// Demo 2026-12-14: position 3656727263 opened by order 400198687
    /// (0.000638); half closed by order 400202914, which eToro reports as
    /// child 3656727277 (history: `parentPositionId` 0, same `orderId`);
    /// the rest closed by 400206521. Real ids and units. Mid-way the
    /// books' parent holds what the account holds; at the end both closes
    /// count against the parent and match the history.
    #[tokio::test]
    async fn a_partial_close_under_a_child_id_counts_against_its_parent() {
        let db = TempDb::new().await;
        let s = &db.store;
        let inst = btc();
        let history_rows = [
            r#"{"closeRate":46982.28,"closeTimestamp":"2026-12-14T08:36:08.903Z","positionId":3656727277,"instrumentId":100000,"isBuy":true,"leverage":1,"orderId":400198687,"parentPositionId":0,"fees":0.0,"units":0.000319}"#,
            r#"{"closeRate":46993.7,"closeTimestamp":"2026-12-14T08:36:23.69Z","positionId":3656727263,"instrumentId":100000,"isBuy":true,"leverage":1,"orderId":400198687,"parentPositionId":0,"fees":0.0,"units":0.000319}"#,
        ];
        for (side, qty, venue) in [
            (Side::Buy, dec!(0.000638), "open-400198687-3656727263"),
            (Side::Sell, dec!(0.000319), "close-400202914-3656727277"),
        ] {
            s.record_venue_fill(&fill(side, qty), &inst, venue, "tb1-o-1")
                .await
                .unwrap();
        }
        let check = |pnl: &'static str, history: String| {
            let s = s.clone();
            async move {
                positions_at(
                    &Pnl(pnl.into(), Some(history)),
                    &[(btc(), 100000)],
                    &s.all_trades().await.unwrap(),
                    &s.list_holdings().await.unwrap(),
                    &[],
                    &[],
                    NOW,
                )
                .await
                .unwrap()
            }
        };
        let mid = check(
            r#"{"clientPortfolio":{"positions":[{"positionID":3656727263,"openDateTime":"2026-12-14T08:35:50.003Z","instrumentID":100000,"isBuy":true,"leverage":1,"units":0.000319,"settlementTypeID":1}],"credit":1}}"#,
            format!("[{}]", history_rows[0]),
        )
        .await;
        let lines: Vec<String> = mid.iter().map(|f| f.to_string()).collect();
        assert!(mid.iter().all(|f| f.level != Level::Error), "{lines:#?}");
        assert!(
            mid.iter()
                .any(|f| f.text.contains("1 open position(s) match")),
            "{lines:#?}"
        );

        s.record_venue_fill(
            &fill(Side::Sell, dec!(0.000319)),
            &inst,
            "close-400206521-3656727263",
            "tb1-o-2",
        )
        .await
        .unwrap();
        let end = check(
            r#"{"clientPortfolio":{"positions":[],"credit":1}}"#,
            format!("[{}]", history_rows.join(",")),
        )
        .await;
        let lines: Vec<String> = end.iter().map(|f| f.to_string()).collect();
        assert!(end.iter().all(|f| f.level != Level::Error), "{lines:#?}");
        assert!(
            end.iter()
                .any(|f| f.text.contains("1 closed position(s) match")),
            "{lines:#?}"
        );
    }

    #[test]
    fn position_ids_are_read_from_venue_ids() {
        assert_eq!(
            open_of("open-394898072-3644945509"),
            Some((394898072, 3644945509))
        );
        assert_eq!(open_of("close-1-2"), None);
        assert_eq!(position_of("open-394898072-3644945509"), Some(3644945509));
        assert_eq!(position_of("close-0-7"), Some(7));
        assert_eq!(position_of("venue-7"), None);
        assert_eq!(position_of("open-7"), None);
    }
}
