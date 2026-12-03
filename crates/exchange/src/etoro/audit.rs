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
//! a split changed its units). One read of the portfolio; nothing written.

use super::broker::{EtoroApi, parse_positions};
use super::client::Pool;
use crate::ExchangeError;
use crate::audit::Finding;
use bot_core::{Instrument, Position, Side};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use storage::LoggedTrade;

/// Checks each of `instruments` (with its eToro id) against the account
/// (module docs).
pub async fn positions(
    api: &dyn EtoroApi,
    instruments: &[(Instrument, i64)],
    trades: &[LoggedTrade],
    holdings: &[Position],
) -> Result<Vec<Finding>, ExchangeError> {
    let body = api
        .get(
            Pool::Info,
            &api.account().path(
                "/api/v1/trading/info/real/pnl",
                "/api/v1/trading/info/demo/pnl",
            ),
        )
        .await?;
    let account = parse_positions(&body)?;
    let mut out = Vec::new();
    for (inst, etoro_id) in instruments {
        let id = Some(&inst.id);
        let mut books: BTreeMap<i64, Decimal> = BTreeMap::new();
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
            let units = books.entry(position).or_default();
            match t.fill.side {
                Side::Buy => *units += t.fill.qty.get(),
                Side::Sell => *units -= t.fill.qty.get(),
            }
        }
        let venue: BTreeMap<i64, Decimal> = account
            .iter()
            .filter(|p| p.etoro_id == *etoro_id)
            .map(|p| (p.position_id, p.units))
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
                (false, Some(v)) => out.push(Finding::error(
                    id,
                    format!(
                        "position {pid}: the books hold {}, the account {}: a split or a \
                         partial close outside the bot",
                        units.normalize(),
                        v.normalize()
                    ),
                )),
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
    }
    Ok(out)
}

/// The position a stored eToro fill belongs to: the last `-` field of
/// `open-<order>-<position>` / `close-<order>-<position>`.
fn position_of(venue_id: &str) -> Option<i64> {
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

    struct Pnl(String);

    #[async_trait::async_trait]
    impl EtoroApi for Pnl {
        fn account(&self) -> Account {
            Account::Demo
        }
        async fn get(&self, _: Pool, path: &str) -> Result<String, ExchangeError> {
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
        let found = positions(
            &Pnl(pnl),
            &[(inst, 100000)],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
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
        assert_eq!(found.len(), 3, "{lines:#?}");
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
        let found = positions(
            &Pnl(r#"{"clientPortfolio":{"positions":[],"credit":1}}"#.into()),
            &[(inst, 100000)],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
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

    #[test]
    fn position_ids_are_read_from_venue_ids() {
        assert_eq!(position_of("open-394898072-3644945509"), Some(3644945509));
        assert_eq!(position_of("close-0-7"), Some(7));
        assert_eq!(position_of("venue-7"), None);
        assert_eq!(position_of("open-7"), None);
    }
}
