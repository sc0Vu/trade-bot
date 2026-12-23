use crate::{BacktestProvider, Report};
use engine::{EngineConfig, EngineError};
use strategy::{Params, Strategy};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BacktestError {
    #[error(transparent)]
    Engine(#[from] EngineError),
}

/// Runs `strategy` over the provider's candles through the shared engine
/// loop and reports the result. The provider's initial cash is both the
/// broker's balance and the report's starting equity.
pub async fn run_backtest(
    provider: &BacktestProvider,
    strategy: &mut dyn Strategy,
    params: Params,
    config: &EngineConfig,
) -> Result<Report, BacktestError> {
    let run = engine::run(provider, strategy, params, config).await?;
    Ok(Report::compute_with_cash(
        &run,
        provider.candles(),
        provider.events(),
        provider.instruments(),
        provider.initial_cash(),
        provider.earn(),
        provider.dividend_terms(),
        provider.cash_interest(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PaperConfig;
    use crate::test_support::{btcusdt, candle};
    use bot_core::Notional;
    use exchange::paper::{BpsSlippage, FeeAsset, RateFee};
    use rust_decimal_macros::dec;

    /// Owner-confirmed engine scenario (see engine tests), now through
    /// BacktestProvider and the report: 1000 USDT budget, fee 0.1% in base,
    /// no slippage -> spend 999.99999, hold 9.89108901 BTC.
    /// Equity at c2 close 103: cash 0.00001 + 9.89108901 * 103
    /// (= 1018.78216803) = 1018.78217803.
    #[tokio::test]
    async fn buy_and_hold_through_backtest_provider() {
        let id = btcusdt().id.clone();
        let provider = BacktestProvider::new(
            vec![btcusdt()],
            vec![
                candle(&id, 0, ["100", "101", "99", "100"]),
                candle(&id, 1, ["101", "103", "100", "102"]),
                candle(&id, 2, ["102", "104", "101", "103"]),
            ],
            PaperConfig {
                fees: RateFee::new(dec!(0.001), dec!(0.001), FeeAsset::Received).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        );
        let params = Params::from_toml(
            "coin = \"binance:BTCUSDT\"\nquote_amount = \"1000\"\nfee = \"0.001\"\nslippage_bps = \"0\"",
        )
        .unwrap();
        let mut s = strategy::build("buy_and_hold", &params).unwrap();
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let r = run_backtest(&provider, s.as_mut(), params, &config)
            .await
            .unwrap();
        assert_eq!(r.fills, 1);
        assert_eq!(r.closed_trades, 0);
        assert_eq!(r.realized_pnl, Notional::ZERO);
        assert_eq!(r.final_equity, Notional::new(dec!(1018.78217803)));
        // 1000 budget, 999.99999 spent: never below zero.
        assert_eq!(r.min_cash, Notional::new(dec!(0.00001)));
    }

    /// A US stock (Alpaca's rules: cent tick, 9-decimal lot, $1 minimum,
    /// no commission) runs through the same provider and engine: 1,000
    /// budget at c1's open 172.02 buys lot(1000 / 172.02) = 5.813277525
    /// shares for 999.9999998505; equity at c2's close 174.5 = 0.0000001495
    /// + 5.813277525 × 174.5 (= 1014.4169281125) = 1014.416928262.
    #[tokio::test]
    async fn a_us_stock_buys_fractional_shares_through_the_engine() {
        use bot_core::{Asset, AssetClass, Instrument, InstrumentSpec, Price, Qty};
        let aapl = Instrument::new(InstrumentSpec {
            id: "alpaca:AAPL".parse().unwrap(),
            class: AssetClass::UsEquity,
            base: Asset::new("AAPL").unwrap(),
            quote: Asset::new("USD").unwrap(),
            tick_size: Price::new(dec!(0.01)),
            lot_size: Qty::new(dec!(0.000000001)),
            min_qty: Qty::new(dec!(0.000000001)),
            min_notional: Notional::new(dec!(1)),
            price_band: None,
            max_open_orders: None,
            max_open_stops: None,
        })
        .unwrap();
        let id = aapl.id.clone();
        let provider = BacktestProvider::new(
            vec![aapl],
            vec![
                candle(&id, 0, ["171", "172", "170", "171.5"]),
                candle(&id, 1, ["172.02", "173", "171", "172.5"]),
                candle(&id, 2, ["172.5", "175", "172", "174.5"]),
            ],
            PaperConfig {
                fees: RateFee::zero(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        );
        let params = Params::from_toml(
            "coin = \"alpaca:AAPL\"\nquote_amount = \"1000\"\nfee = \"0\"\nslippage_bps = \"0\"",
        )
        .unwrap();
        let mut s = strategy::build("buy_and_hold", &params).unwrap();
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let r = run_backtest(&provider, s.as_mut(), params, &config)
            .await
            .unwrap();
        assert_eq!(r.fills, 1);
        assert_eq!(r.final_equity, Notional::new(dec!(1014.416928262)));
        assert_eq!(r.min_cash, Notional::new(dec!(0.0000001495)));
    }

    /// buy_and_hold, 1,000 of 2,000, no fee or slippage, across a 4-for-1
    /// split at 02:30 (inside c2). Bought 10 at c1's open 100. c2 opened
    /// and closed at the old scale (a live bar delivered before eToro
    /// switched): judged against c1's rescaled close 26 (old above 52), it
    /// is marked at 104.4 / 4 = 26.1. Equity: c0 2,000; c1 1,000 + 10 ×
    /// 104 = 2,040; c2 1,000 + 40 × 26.1 = 2,044; c3 1,000 + 40 × 26.5 =
    /// 2,060. Unsplit, c3 would read 1,265 (a 38% crash that never was).
    #[tokio::test]
    async fn a_split_keeps_the_holdings_value() {
        let id = btcusdt().id.clone();
        let split = bot_core::Split::new(bot_core::SplitSpec {
            instrument: id.clone(),
            ratio: dec!(4),
            at: bot_core::Timestamp::from_millis(2 * 3_600_000 + 1_800_000),
        })
        .unwrap();
        let (provider, n) = BacktestProvider::new(
            vec![btcusdt()],
            vec![
                candle(&id, 0, ["100", "100", "100", "100"]),
                candle(&id, 1, ["100", "105", "99", "104"]),
                candle(&id, 2, ["104", "106", "103", "104.4"]),
                candle(&id, 3, ["26", "27", "25", "26.5"]),
            ],
            PaperConfig {
                fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(2000)),
            },
        )
        .with_splits(&[split]);
        assert_eq!(n, 1);
        let params = Params::from_toml(
            "coin = \"binance:BTCUSDT\"\nquote_amount = \"1000\"\nfee = \"0\"\nslippage_bps = \"0\"",
        )
        .unwrap();
        let mut s = strategy::build("buy_and_hold", &params).unwrap();
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let r = run_backtest(&provider, s.as_mut(), params, &config)
            .await
            .unwrap();
        let curve: Vec<Notional> = r.equity_curve.iter().map(|(_, e)| *e).collect();
        let n = |v: &str| Notional::new(v.parse().unwrap());
        assert_eq!(curve, vec![n("2000"), n("2040"), n("2044"), n("2060")]);
        assert_eq!(r.final_equity, n("2060"));
        assert_eq!(r.fills, 1);
    }

    /// buy_and_hold spends 1,000 of 2,000 (no costs), decided at c0's
    /// close. Fills capped at half a bar's quote volume: c1 traded 1,500
    /// (1,000 > 750: waits), c2 traded 2,000 (fits): 8 bought at c2's
    /// open 125. Equity 2,000, 2,000, 2,000, then 1,000 + 8 × 150 = 2,200.
    /// Uncapped it buys 10 at c1's open 100 and ends at 2,500.
    #[tokio::test]
    async fn a_volume_cap_delays_a_fill_to_a_bar_that_can_take_it() {
        let id = btcusdt().id.clone();
        let bar = |i, px: &str, qv: &str| {
            bot_core::Candle::new(bot_core::CandleSpec {
                quote_volume: Notional::new(qv.parse().unwrap()),
                ..candle(&id, i, [px, px, px, px]).into()
            })
            .unwrap()
        };
        let candles = vec![
            bar(0, "100", "100000"),
            bar(1, "100", "1500"),
            bar(2, "125", "2000"),
            bar(3, "150", "100000"),
        ];
        let n = |v: &str| Notional::new(v.parse().unwrap());
        for (share, curve) in [
            (Some(dec!(0.5)), ["2000", "2000", "2000", "2200"]),
            (None, ["2000", "2000", "2250", "2500"]),
        ] {
            let mut provider = BacktestProvider::new(
                vec![btcusdt()],
                candles.clone(),
                PaperConfig {
                    fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
                    slippage: BpsSlippage::zero(),
                    initial_cash: n("2000"),
                },
            );
            if let Some(s) = share {
                provider = provider.with_max_volume_share(s).unwrap();
            }
            let params = Params::from_toml(
                "coin = \"binance:BTCUSDT\"\nquote_amount = \"1000\"\nfee = \"0\"\nslippage_bps = \"0\"",
            )
            .unwrap();
            let mut s = strategy::build("buy_and_hold", &params).unwrap();
            let config = EngineConfig {
                whitelist: vec![id.clone()],
                history_len: 10,
                ..Default::default()
            };
            let r = run_backtest(&provider, s.as_mut(), params, &config)
                .await
                .unwrap();
            let got: Vec<Notional> = r.equity_curve.iter().map(|(_, e)| *e).collect();
            assert_eq!(got, curve.map(n).to_vec(), "share {share:?}");
            assert_eq!(r.fills, 1);
        }
    }

    /// Records the strategy's view of realized P&L at each funding event,
    /// after the engine settled it.
    struct Watch {
        inner: Box<dyn Strategy>,
        seen: Vec<Notional>,
    }

    impl Strategy for Watch {
        fn name(&self) -> &str {
            "watch"
        }
        fn on_event(
            &mut self,
            ctx: &mut strategy::Context,
            e: &bot_core::MarketEvent,
        ) -> Vec<bot_core::Signal> {
            if let bot_core::MarketEvent::Funding { instrument, .. } = e {
                self.seen.push(ctx.position(instrument).realized_pnl());
            }
            if let bot_core::MarketEvent::CorporateAction(bot_core::CorpAction::Dividend(d)) = e {
                self.seen.push(ctx.position(&d.instrument).realized_pnl());
            }
            self.inner.on_event(ctx, e)
        }
        fn on_fill(&mut self, ctx: &mut strategy::Context, f: &bot_core::Fill) {
            self.inner.on_fill(ctx, f)
        }
    }

    /// buy_and_hold, 500 of 1,000, no fee: 5 bought @ 100 at t1's open. A
    /// 2.00 dividend cut at t2's open (after t1 settled: entitled), 30%
    /// withheld: 5 × 2 × 0.7 = 7, which the strategy sees in realized at
    /// that event. Another stock's dividend: nothing. Equity at t2's close
    /// 120: 500 + 7 + 5 × 120 = 1,107.
    #[tokio::test]
    async fn a_dividend_reaches_broker_strategy_and_report_alike() {
        use bot_core::{Dividend, DividendSpec, DividendTerms, Timestamp};
        let spot = btcusdt();
        let id = spot.id.clone();
        let div = |sym: &str| {
            Dividend::new(DividendSpec {
                instrument: format!("binance:{sym}").parse().unwrap(),
                per_unit: dec!(2),
                at: Timestamp::from_millis(2 * crate::test_support::HOUR),
            })
            .unwrap()
        };
        let list = crate::DividendList {
            symbols: vec!["BTCUSDT".parse().unwrap(), "ETHUSDT".parse().unwrap()],
            from: Timestamp::from_millis(0),
            dividends: vec![div("BTCUSDT"), div("ETHUSDT")],
        };
        let (provider, notes) = BacktestProvider::new(
            vec![spot],
            vec![
                candle(&id, 0, ["100", "100", "100", "100"]),
                candle(&id, 1, ["100", "110", "100", "110"]),
                candle(&id, 2, ["110", "120", "110", "120"]),
            ],
            PaperConfig {
                fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_dividends(&[list], DividendTerms::new(dec!(0.7), dec!(1)).unwrap());
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].1, 1, "only the universe's own dividend");
        let params = Params::from_toml(
            "coin = \"binance:BTCUSDT\"\nquote_amount = \"500\"\nfee = \"0\"\nslippage_bps = \"0\"",
        )
        .unwrap();
        let mut s = Watch {
            inner: strategy::build("buy_and_hold", &params).unwrap(),
            seen: Vec::new(),
        };
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let r = run_backtest(&provider, &mut s, params, &config)
            .await
            .unwrap();
        assert_eq!(s.seen, vec![Notional::new(dec!(7))]);
        assert_eq!(r.dividends, Notional::new(dec!(7)));
        assert_eq!(r.final_equity, Notional::new(dec!(1107)));
        assert_eq!(r.min_cash, Notional::new(dec!(500)));
    }

    /// buy_and_hold on a perpetual, isolated 2x, wallet 1,000, taker 0.1%
    /// in quote: the 1,000 budget buys 10 @ 100 at t1's open (fee 1,
    /// margin 500). Funding 0.1% at mark 110 at t2's open: the long pays
    /// 1.1, and the strategy sees realized −2.1 at that event. Equity at
    /// t2's close 120: 1,000 − 1 − 1.1 + 10 × (120 − 100) = 1,197.9.
    #[tokio::test]
    async fn a_perpetual_backtest_runs_through_the_engine_with_funding() {
        use bot_core::margin::{Bracket, Brackets, MarginMode};
        use bot_core::{AssetClass, Instrument, InstrumentSpec, MarketEvent, Price, Timestamp};
        use exchange::paper::PerpTerms;
        use std::collections::HashMap;
        let perp = Instrument::new(InstrumentSpec {
            class: AssetClass::Perpetual,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let id = perp.id.clone();
        let brackets = Brackets::new(vec![Bracket {
            floor: Notional::ZERO,
            cap: Notional::new(dec!(1000000)),
            max_leverage: 20,
            rate: dec!(0.004),
            cum: dec!(0),
        }])
        .unwrap();
        let provider = BacktestProvider::new(
            vec![perp],
            vec![
                candle(&id, 0, ["100", "100", "100", "100"]),
                candle(&id, 1, ["100", "110", "100", "110"]),
                candle(&id, 2, ["110", "120", "110", "120"]),
            ],
            PaperConfig {
                fees: RateFee::new(dec!(0.001), dec!(0.001), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_perp(crate::PerpSetup {
            terms: HashMap::from([(
                id.clone(),
                PerpTerms {
                    leverage: 2,
                    mode: MarginMode::Isolated,
                    brackets,
                    close_out: None,
                },
            )]),
            clearance: dec!(0.0125),
        })
        .with_events(vec![MarketEvent::Funding {
            instrument: id.clone(),
            rate: dec!(0.001),
            mark: Price::new(dec!(110)),
            ts: Timestamp::from_millis(2 * crate::test_support::HOUR),
        }]);
        let params = Params::from_toml(
            "coin = \"binance:BTCUSDT\"\nquote_amount = \"1000\"\nfee = \"0.001\"\nslippage_bps = \"0\"",
        )
        .unwrap();
        let mut s = Watch {
            inner: strategy::build("buy_and_hold", &params).unwrap(),
            seen: Vec::new(),
        };
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let r = run_backtest(&provider, &mut s, params, &config)
            .await
            .unwrap();
        assert_eq!(r.fills, 1);
        assert_eq!(s.seen, vec![Notional::new(dec!(-2.1))]);
        assert_eq!(r.funding, Notional::new(dec!(-1.1)));
        assert_eq!(r.final_equity, Notional::new(dec!(1197.9)));
    }

    /// An eToro-style CFD backtest, 1x, 0.15% each way: short 1 at 100
    /// (fee 0.15), short 1 more at 120 (fee 0.18) → 2 short, entry 110,
    /// close-out at 110 × 1.5 = 165. t3's high 151 doesn't reach it; t4
    /// opens at 150 and trades to 170: bought back at 165, loss 2 × 55 =
    /// 110, fee 0.495. Equity 1,000 − 0.15 − 0.18 − 110 − 0.495 = 889.175.
    #[tokio::test]
    async fn a_cfd_short_backtest_is_closed_out_at_half_its_margin() {
        use bot_core::AssetClass;
        use exchange::Provider;
        let spot = btcusdt();
        let id = spot.id.clone();
        let provider = BacktestProvider::new(
            vec![spot],
            vec![
                candle(&id, 0, ["100", "100", "100", "100"]),
                candle(&id, 1, ["100", "100", "100", "100"]),
                candle(&id, 2, ["100", "100", "100", "100"]),
                candle(&id, 3, ["120", "151", "120", "140"]),
                candle(&id, 4, ["150", "170", "150", "160"]),
            ],
            PaperConfig {
                fees: RateFee::new(dec!(0.0015), dec!(0.0015), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .as_cfds(1)
        .unwrap();
        assert_eq!(provider.asset_classes(), &[AssetClass::Cfd]);
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let r = run_backtest(&provider, &mut Shorter, Params::default(), &config)
            .await
            .unwrap();
        assert_eq!(r.fills, 3, "two shorts and the close-out");
        assert_eq!(r.final_equity, Notional::new(dec!(889.175)));
    }

    /// 1x CFD, cash 101: short 1 at t1's open 100 (fee 0.15) → margin
    /// 100, wallet 0.85; the t2 sell is refused (no margin). t3 opens at
    /// 300, past the 150 close-out: bought back at 300, loss 200, fee
    /// 0.45 → wallet 0.85 + 100 − 200 − 0.45 = −99.6, floored at 0
    /// (negative balance protection): the venue absorbs 99.6. The report
    /// books the same: equity 101 − 0.15 − 200 − 0.45 + 99.6 = 0, not
    /// −99.6.
    #[tokio::test]
    async fn a_loss_the_venue_absorbs_is_absorbed_in_the_report_too() {
        let spot = btcusdt();
        let id = spot.id.clone();
        let provider = BacktestProvider::new(
            vec![spot],
            vec![
                candle(&id, 0, ["100", "100", "100", "100"]),
                candle(&id, 1, ["100", "100", "100", "100"]),
                candle(&id, 2, ["100", "100", "100", "100"]),
                candle(&id, 3, ["300", "300", "300", "300"]),
            ],
            PaperConfig {
                fees: RateFee::new(dec!(0.0015), dec!(0.0015), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(101)),
            },
        )
        .as_cfds(1)
        .unwrap();
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let r = run_backtest(&provider, &mut Shorter, Params::default(), &config)
            .await
            .unwrap();
        assert_eq!(r.fills, 2, "the short and the close-out");
        assert_eq!(r.forgiven, Notional::new(dec!(99.6)));
        assert_eq!(r.final_equity, Notional::ZERO);
        assert!(!r.min_cash.is_negative(), "{}", r.min_cash);
    }

    /// Sells 1 (base) at t0's close and again at t2's close.
    struct Shorter;

    impl Strategy for Shorter {
        fn name(&self) -> &str {
            "shorter"
        }
        fn on_candle(
            &mut self,
            _ctx: &mut strategy::Context,
            c: &bot_core::Candle,
        ) -> Vec<bot_core::Signal> {
            let i = c.open_time.as_millis() / crate::test_support::HOUR;
            if i != 0 && i != 2 {
                return vec![];
            }
            vec![bot_core::Signal::Submit {
                instrument: c.instrument.clone(),
                side: bot_core::Side::Sell,
                size: bot_core::Size::Base(bot_core::Qty::new(dec!(1))),
                kind: bot_core::OrderKind::Market,
            }]
        }
    }

    /// A perpetual short under a delisting (announced at t1's close, at
    /// 5h, exit lead 2h): the t0 sell opens short 1 (fills t1's open);
    /// the t2 sell would add to it → refused; from 3h the engine buys the
    /// short back (t3's close → fills at t4's open, 100): flat, wallet
    /// whole (no fees, flat prices).
    #[tokio::test]
    async fn a_delisting_closes_a_perpetual_short_and_refuses_adding_to_it() {
        use bot_core::margin::{Bracket, Brackets, MarginMode};
        use bot_core::{AssetClass, Instrument, InstrumentSpec, MarketEvent, Side, Timestamp};
        use exchange::paper::PerpTerms;
        use std::collections::HashMap;
        let hour = crate::test_support::HOUR;
        let perp = Instrument::new(InstrumentSpec {
            class: AssetClass::Perpetual,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let id = perp.id.clone();
        let brackets = Brackets::new(vec![Bracket {
            floor: Notional::ZERO,
            cap: Notional::new(dec!(1000000)),
            max_leverage: 20,
            rate: dec!(0.004),
            cum: dec!(0),
        }])
        .unwrap();
        let provider = BacktestProvider::new(
            vec![perp],
            (0..6)
                .map(|i| candle(&id, i, ["100", "100", "100", "100"]))
                .collect(),
            PaperConfig {
                fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_perp(crate::PerpSetup {
            terms: HashMap::from([(
                id.clone(),
                PerpTerms {
                    leverage: 5,
                    mode: MarginMode::Isolated,
                    brackets,
                    close_out: None,
                },
            )]),
            clearance: dec!(0.0125),
        })
        .with_events(vec![MarketEvent::Delisting {
            instrument: id.clone(),
            at: Some(Timestamp::from_millis(5 * hour)),
            ts: Timestamp::from_millis(2 * hour - 1),
        }]);
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            delist_exit: std::time::Duration::from_secs(2 * 3600),
            ..Default::default()
        };
        let run = engine::run(&provider, &mut Shorter, Params::default(), &config)
            .await
            .unwrap();
        let fills: Vec<(Side, i64)> = run
            .fills
            .iter()
            .map(|f| (f.side, f.ts.as_millis() / hour))
            .collect();
        assert_eq!(fills, vec![(Side::Sell, 1), (Side::Buy, 4)]);
        assert_eq!(run.rejections.len(), 1);
        assert!(
            run.rejections[0].reason.contains("reduce"),
            "{}",
            run.rejections[0].reason
        );
        let r = Report::compute_full(
            &run,
            provider.candles(),
            provider.events(),
            provider.instruments(),
            provider.initial_cash(),
            None,
        );
        assert_eq!(r.final_equity, Notional::new(dec!(1000)));
    }

    /// Margin through the engine: short 1 @ 100 isolated 5x, wallet 1,000
    /// (no fees): margin 20, LP (20 + 100)/1.004 = 119.52 → 119.53. At t1's
    /// close the strategy adds 30 (LP 150/1.004 = 149.402… → 149.41), asks
    /// to take 1,000 out (refused by the broker) and to add to a symbol
    /// outside the whitelist (refused by the engine). t3's high 130 would
    /// have liquidated the old margin and doesn't; t4's 160 liquidates at
    /// 149.41: loss 49.41, the 0.59 left goes as clearance. Equity 950 =
    /// 1,000 − the 50 of margin lost.
    #[tokio::test]
    async fn a_strategy_adds_isolated_margin_to_defer_liquidation() {
        use bot_core::margin::{Bracket, Brackets, MarginMode};
        use bot_core::{AssetClass, Decimal, Instrument, InstrumentSpec, Side, Signal};
        use exchange::paper::PerpTerms;
        use std::collections::HashMap;
        struct Topper;
        impl Strategy for Topper {
            fn name(&self) -> &str {
                "topper"
            }
            fn on_candle(
                &mut self,
                _: &mut strategy::Context,
                c: &bot_core::Candle,
            ) -> Vec<Signal> {
                let id = c.instrument.clone();
                match c.open_time.as_millis() / crate::test_support::HOUR {
                    0 => vec![Signal::Submit {
                        instrument: id,
                        side: Side::Sell,
                        size: bot_core::Size::Base(bot_core::Qty::new(dec!(1))),
                        kind: bot_core::OrderKind::Market,
                    }],
                    1 => vec![
                        Signal::AdjustMargin {
                            instrument: id.clone(),
                            delta: Notional::new(dec!(30)),
                        },
                        Signal::AdjustMargin {
                            instrument: id,
                            delta: Notional::new(dec!(-1000)),
                        },
                        Signal::AdjustMargin {
                            instrument: "binance:ETHUSDT".parse().unwrap(),
                            delta: Notional::new(dec!(5)),
                        },
                    ],
                    _ => vec![],
                }
            }
        }
        let perp = Instrument::new(InstrumentSpec {
            class: AssetClass::Perpetual,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let id = perp.id.clone();
        let bars = [
            ["100", "100", "100", "100"],
            ["100", "100", "100", "100"],
            ["100", "100", "100", "100"],
            ["100", "130", "100", "100"],
            ["100", "160", "100", "150"],
        ]
        .iter()
        .enumerate()
        .map(|(i, b)| candle(&id, i as i64, *b))
        .collect();
        let brackets = Brackets::new(vec![Bracket {
            floor: Notional::ZERO,
            cap: Notional::new(dec!(1000000)),
            max_leverage: 20,
            rate: dec!(0.004),
            cum: dec!(0),
        }])
        .unwrap();
        let provider = BacktestProvider::new(
            vec![perp],
            bars,
            PaperConfig {
                fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_perp(crate::PerpSetup {
            terms: HashMap::from([(
                id.clone(),
                PerpTerms {
                    leverage: 5,
                    mode: MarginMode::Isolated,
                    brackets,
                    close_out: None,
                },
            )]),
            clearance: dec!(0.0125),
        });
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let run = engine::run(&provider, &mut Topper, Params::default(), &config)
            .await
            .unwrap();
        let fills: Vec<(Side, Decimal, i64)> = run
            .fills
            .iter()
            .map(|f| {
                (
                    f.side,
                    f.price.get(),
                    f.ts.as_millis() / crate::test_support::HOUR,
                )
            })
            .collect();
        assert_eq!(
            fills,
            vec![(Side::Sell, dec!(100), 1), (Side::Buy, dec!(149.41), 4)]
        );
        let reasons: Vec<&str> = run.rejections.iter().map(|r| r.reason.as_str()).collect();
        assert_eq!(reasons.len(), 2, "{reasons:?}");
        assert!(reasons[0].contains("initial margin"), "{reasons:?}");
        assert!(reasons[1].contains("not in the whitelist"), "{reasons:?}");
        let r = Report::compute_full(
            &run,
            provider.candles(),
            provider.events(),
            provider.instruments(),
            provider.initial_cash(),
            None,
        );
        assert_eq!(r.final_equity, Notional::new(dec!(950)));
    }

    /// sma_long_short (SMA 3, notional 1,000) on a perpetual, isolated 2x,
    /// wallet 1,000, no fees or slippage; each bar opens at the previous
    /// close. Closes 100 100 100 110 90 80 120 120:
    /// - t3 (110 > SMA 103.33): buy 9.0909 → t4's open 110, margin 499.9995.
    /// - t4 (90 < SMA 100): flip, first half: close the 9.0909 reduce-only
    ///   → t5's open 90: realized −9.0909 × 20 = −181.818, wallet 818.182.
    /// - t5 (80 < SMA 93.33), flat: short 1000/80 = 12.5 → t6's open 80,
    ///   margin 500.
    /// - t6's high 120 crosses the short's liquidation price (500 + 12.5 ·
    ///   80) / (12.5 · 1.004) = 119.5219 → closed at 119.53 (tick against
    ///   the trader): loss 12.5 · 39.53 = 494.125, clearance fee 18.68
    ///   capped at the 5.875 left: the whole 500 margin. Wallet 318.182.
    /// - t6 and t7 (120 > SMA): long 8.33333 needs 499.9998 margin >
    ///   318.182 → refused twice.
    /// Final equity 318.182, realized −681.818. The old one-order flip was
    /// refused here and left a losing short open (ended 484.8487): lucky
    /// in this path, but a refused exit is the failure the change removes.
    #[tokio::test]
    async fn sma_long_short_trades_both_sides_of_a_perpetual() {
        use bot_core::margin::{Bracket, Brackets, MarginMode};
        use bot_core::{AssetClass, Decimal, Instrument, InstrumentSpec, Side};
        use exchange::paper::PerpTerms;
        use std::collections::HashMap;
        let perp = Instrument::new(InstrumentSpec {
            class: AssetClass::Perpetual,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let id = perp.id.clone();
        let closes = ["100", "100", "100", "110", "90", "80", "120", "120"];
        let mut prev = "100";
        let mut bars = Vec::new();
        for (i, c) in closes.iter().enumerate() {
            let (o, cl): (Decimal, Decimal) = (prev.parse().unwrap(), c.parse().unwrap());
            let (h, l) = (o.max(cl).to_string(), o.min(cl).to_string());
            bars.push(candle(&id, i as i64, [prev, &h, &l, c]));
            prev = c;
        }
        let brackets = Brackets::new(vec![Bracket {
            floor: Notional::ZERO,
            cap: Notional::new(dec!(1000000)),
            max_leverage: 20,
            rate: dec!(0.004),
            cum: dec!(0),
        }])
        .unwrap();
        let provider = BacktestProvider::new(
            vec![perp],
            bars,
            PaperConfig {
                fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_perp(crate::PerpSetup {
            terms: HashMap::from([(
                id.clone(),
                PerpTerms {
                    leverage: 2,
                    mode: MarginMode::Isolated,
                    brackets,
                    close_out: None,
                },
            )]),
            clearance: dec!(0.0125),
        });
        let params = Params::from_toml(
            "coin = \"binance:BTCUSDT\"\nsma_period = 3\nnotional = \"1000\"\nfee = \"0\"\nslippage_bps = \"0\"",
        )
        .unwrap();
        let mut s = strategy::build("sma_long_short", &params).unwrap();
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let run = engine::run(&provider, s.as_mut(), params, &config)
            .await
            .unwrap();
        let fills: Vec<(Side, Decimal, Decimal)> = run
            .fills
            .iter()
            .map(|f| (f.side, f.qty.get(), f.price.get()))
            .collect();
        assert_eq!(
            fills,
            vec![
                (Side::Buy, dec!(9.0909), dec!(110)),
                (Side::Sell, dec!(9.0909), dec!(90)),
                (Side::Sell, dec!(12.5), dec!(80)),
                (Side::Buy, dec!(12.5), dec!(119.53)),
            ]
        );
        assert_eq!(run.rejections.len(), 2);
        assert!(run.rejections.iter().all(|r| r.reason.contains("margin")));
        let r = Report::compute_full(
            &run,
            provider.candles(),
            provider.events(),
            provider.instruments(),
            provider.initial_cash(),
            None,
        );
        assert_eq!(r.final_equity, Notional::new(dec!(318.182)));
        assert_eq!(r.realized_pnl, Notional::new(dec!(-681.818)));
        // Peak 1,000 → trough 318.182.
        assert_eq!(r.max_drawdown, dec!(0.681818));
    }

    /// GTC limit buy 1 @ 100 and an IOC limit buy at t0's close.
    struct LimitBuyer;

    impl Strategy for LimitBuyer {
        fn name(&self) -> &str {
            "limit_buyer"
        }
        fn on_candle(
            &mut self,
            _ctx: &mut strategy::Context,
            c: &bot_core::Candle,
        ) -> Vec<bot_core::Signal> {
            if c.open_time.as_millis() != 0 {
                return vec![];
            }
            let limit = |tif| bot_core::Signal::Submit {
                instrument: c.instrument.clone(),
                side: bot_core::Side::Buy,
                size: bot_core::Size::Base(bot_core::Qty::new(dec!(1))),
                kind: bot_core::OrderKind::Limit {
                    price: bot_core::Price::new(dec!(100)),
                    tif,
                },
            };
            vec![
                limit(bot_core::TimeInForce::Gtc),
                limit(bot_core::TimeInForce::Ioc),
            ]
        }
    }

    /// eToro's model: t1 opens 101 and only touches 100 (low = 100) → the
    /// GTC limit fills at 100 + 10 bps = 100.10, worse than its limit
    /// (market-if-touched; the default model would wait for a
    /// trade-through and never fill worse than 100). The IOC limit is
    /// refused at submit, as eToro takes none.
    #[tokio::test]
    async fn etoro_limits_fill_on_a_touch_and_ioc_is_refused() {
        let id = btcusdt().id.clone();
        let provider = BacktestProvider::new(
            vec![btcusdt()],
            vec![
                candle(&id, 0, ["101", "101", "101", "101"]),
                candle(&id, 1, ["101", "101", "100", "100.5"]),
            ],
            PaperConfig {
                fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::new(dec!(10)).unwrap(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_touch_fills();
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let run = engine::run(&provider, &mut LimitBuyer, Params::default(), &config)
            .await
            .unwrap();
        assert_eq!(run.fills.len(), 1);
        assert_eq!(run.fills[0].price.get(), dec!(100.10));
        assert_eq!(run.rejections.len(), 1);
        assert!(
            run.rejections[0].reason.contains("immediate-or-cancel"),
            "{}",
            run.rejections[0].reason
        );
    }

    /// The same limit 100 decided on a close of 99: at or above the last
    /// close, live eToro sends it as a market order, so it fills at t1's
    /// open 105 + 10 bps = 105.105 → 105.11 (tick, against the buyer),
    /// not at 100.10 on the touch of 99.
    #[tokio::test]
    async fn an_etoro_limit_through_the_last_close_fills_as_market() {
        let id = btcusdt().id.clone();
        let provider = BacktestProvider::new(
            vec![btcusdt()],
            vec![
                candle(&id, 0, ["99", "99", "99", "99"]),
                candle(&id, 1, ["105", "106", "99", "100"]),
            ],
            PaperConfig {
                fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::new(dec!(10)).unwrap(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_touch_fills();
        let config = EngineConfig {
            whitelist: vec![id],
            history_len: 10,
            ..Default::default()
        };
        let run = engine::run(&provider, &mut LimitBuyer, Params::default(), &config)
            .await
            .unwrap();
        assert_eq!(run.fills.len(), 1);
        assert_eq!(run.fills[0].price.get(), dec!(105.11));
    }

    /// Spot and perp together, two wallets of 1,000, no fees, 1x
    /// isolated. Bar 0 (closes 100) buys 1 spot and shorts 1 perp → both
    /// fill at bar 1's open 100 (spot cash 900; margin 100). Funding 1% at
    /// mark 100 just after bar 2 opens: the short receives 1 · 100 · 0.01
    /// = 1. Bar 2 closes 110 → both closed at bar 3's open 110: spot
    /// +110 → cash 1,010; the short loses 10 → wallet 1,000 + 1 − 10 = 991.
    /// Final equity 2,001 = 2,000 + the funding; both flat.
    #[tokio::test]
    async fn a_hedge_trades_spot_and_perp_from_two_wallets() {
        use bot_core::margin::{Bracket, Brackets, MarginMode};
        use bot_core::{
            AssetClass, Instrument, InstrumentSpec, OrderKind, Price, Qty, Side, Signal, Size,
        };
        use exchange::paper::PerpTerms;
        use std::collections::HashMap;
        use strategy::{Context, Strategy};
        let spot = btcusdt();
        let perp = Instrument::new(InstrumentSpec {
            id: "binance-usdm:BTCUSDT".parse().unwrap(),
            class: AssetClass::Perpetual,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let mut bars = Vec::new();
        for (i, (o, c)) in [
            ("100", "100"),
            ("100", "100"),
            ("100", "110"),
            ("110", "110"),
        ]
        .iter()
        .enumerate()
        {
            let h = if c > o { *c } else { *o };
            for id in [&spot.id, &perp.id] {
                bars.push(candle(id, i as i64, [o, h, o, c]));
            }
        }
        let funding = bot_core::MarketEvent::Funding {
            instrument: perp.id.clone(),
            rate: dec!(0.01),
            mark: Price::new(dec!(100)),
            ts: bot_core::Timestamp::from_millis(2 * crate::test_support::HOUR + 1),
        };
        let brackets = Brackets::new(vec![Bracket {
            floor: Notional::ZERO,
            cap: Notional::new(dec!(1000000)),
            max_leverage: 20,
            rate: dec!(0.004),
            cum: dec!(0),
        }])
        .unwrap();
        let zero = RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap();
        let provider = BacktestProvider::new(
            vec![spot.clone(), perp.clone()],
            bars,
            PaperConfig {
                fees: zero,
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_hedge(crate::HedgeSetup {
            perp: crate::PerpSetup {
                terms: HashMap::from([(
                    perp.id.clone(),
                    PerpTerms {
                        leverage: 1,
                        mode: MarginMode::Isolated,
                        brackets,
                        close_out: None,
                    },
                )]),
                clearance: dec!(0.0125),
            },
            wallet: Notional::new(dec!(1000)),
            fees: zero,
        })
        .with_events(vec![funding]);

        /// Opens the hedge on bar 0's perp candle, closes it on bar 2's.
        struct Hedger(bot_core::InstrumentId, bot_core::InstrumentId);
        impl Strategy for Hedger {
            fn name(&self) -> &str {
                "hedger"
            }
            fn on_candle(&mut self, _: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
                if c.instrument != self.1 {
                    return vec![];
                }
                let one = Qty::new(dec!(1));
                match c.open_time.as_millis() / crate::test_support::HOUR {
                    0 => vec![
                        Signal::Submit {
                            instrument: self.0.clone(),
                            side: Side::Buy,
                            size: Size::Base(one),
                            kind: OrderKind::Market,
                        },
                        Signal::Submit {
                            instrument: self.1.clone(),
                            side: Side::Sell,
                            size: Size::Base(one),
                            kind: OrderKind::Market,
                        },
                    ],
                    2 => vec![
                        Signal::Submit {
                            instrument: self.0.clone(),
                            side: Side::Sell,
                            size: Size::Base(one),
                            kind: OrderKind::Market,
                        },
                        Signal::Reduce {
                            instrument: self.1.clone(),
                            side: Side::Buy,
                            qty: one,
                            kind: OrderKind::Market,
                        },
                    ],
                    _ => vec![],
                }
            }
        }
        let mut s = Hedger(spot.id.clone(), perp.id.clone());
        let config = EngineConfig {
            whitelist: vec![spot.id.clone(), perp.id.clone()],
            history_len: 10,
            ..Default::default()
        };
        let report = run_backtest(&provider, &mut s, Params::default(), &config)
            .await
            .unwrap();
        assert_eq!(report.initial_cash, Notional::new(dec!(2000)));
        assert_eq!(report.fills, 4);
        assert_eq!(report.funding, Notional::new(dec!(1)));
        assert_eq!(report.final_equity, Notional::new(dec!(2001)));
        assert_eq!(report.rejected_signals, 0);
    }

    /// Two wallets of 1,000, nothing traded. Bar 0: 500 spot → futures
    /// (spot 500, futures 1,500); 600 more refused (spot has 500 left);
    /// spot → spot refused by the engine. Bar 1: 1,400 futures → spot
    /// passes (only because the wallet now holds 1,500); 2,000 back
    /// refused (spot 1,900). Three refusals, equity 2,000 throughout:
    /// the report counts both wallets as one cash.
    #[tokio::test]
    async fn transfers_move_cash_between_the_hedge_wallets() {
        use bot_core::margin::{Bracket, Brackets, MarginMode};
        use bot_core::{AssetClass, Instrument, InstrumentSpec, Signal, VenueId};
        use exchange::paper::PerpTerms;
        use std::collections::HashMap;
        use strategy::{Context, Strategy};
        let spot = btcusdt();
        let perp = Instrument::new(InstrumentSpec {
            id: "binance-usdm:BTCUSDT".parse().unwrap(),
            class: AssetClass::Perpetual,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let mut bars = Vec::new();
        for i in 0..3 {
            for id in [&spot.id, &perp.id] {
                bars.push(candle(id, i, ["100", "100", "100", "100"]));
            }
        }
        let brackets = Brackets::new(vec![Bracket {
            floor: Notional::ZERO,
            cap: Notional::new(dec!(1000000)),
            max_leverage: 20,
            rate: dec!(0.004),
            cum: dec!(0),
        }])
        .unwrap();
        let zero = RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap();
        let provider = BacktestProvider::new(
            vec![spot.clone(), perp.clone()],
            bars,
            PaperConfig {
                fees: zero,
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_hedge(crate::HedgeSetup {
            perp: crate::PerpSetup {
                terms: HashMap::from([(
                    perp.id.clone(),
                    PerpTerms {
                        leverage: 1,
                        mode: MarginMode::Isolated,
                        brackets,
                        close_out: None,
                    },
                )]),
                clearance: dec!(0.0125),
            },
            wallet: Notional::new(dec!(1000)),
            fees: zero,
        });

        struct Mover(bot_core::InstrumentId);
        impl Strategy for Mover {
            fn name(&self) -> &str {
                "mover"
            }
            fn on_candle(&mut self, _: &mut Context, c: &bot_core::Candle) -> Vec<Signal> {
                if c.instrument != self.0 {
                    return vec![];
                }
                let v = |s: &str| s.parse::<VenueId>().unwrap();
                let t = |from: &str, to: &str, x: bot_core::Decimal| Signal::Transfer {
                    from: v(from),
                    to: v(to),
                    amount: Notional::new(x),
                };
                match c.open_time.as_millis() / crate::test_support::HOUR {
                    0 => vec![
                        t("binance", "binance-usdm", dec!(500)),
                        t("binance", "binance-usdm", dec!(600)),
                        t("binance", "binance", dec!(1)),
                    ],
                    1 => vec![
                        t("binance-usdm", "binance", dec!(1400)),
                        t("binance-usdm", "binance", dec!(2000)),
                    ],
                    _ => vec![],
                }
            }
        }
        let mut s = Mover(perp.id.clone());
        let config = EngineConfig {
            whitelist: vec![spot.id.clone(), perp.id.clone()],
            history_len: 10,
            ..Default::default()
        };
        let run = engine::run(&provider, &mut s, Params::default(), &config)
            .await
            .unwrap();
        let reasons: Vec<&str> = run.rejections.iter().map(|r| r.reason.as_str()).collect();
        assert_eq!(reasons.len(), 3, "{reasons:?}");
        assert!(reasons[0].contains("free spot balance"), "{reasons:?}");
        assert!(reasons[1].contains("two venues"), "{reasons:?}");
        assert!(
            reasons[2].contains("futures wallet can spare"),
            "{reasons:?}"
        );
        let report = run_backtest(
            &provider,
            &mut Mover(perp.id.clone()),
            Params::default(),
            &config,
        )
        .await
        .unwrap();
        assert_eq!(report.final_equity, Notional::new(dec!(2000)));
        assert!(
            report
                .equity_curve
                .iter()
                .all(|(_, e)| *e == Notional::new(dec!(2000)))
        );
    }
}
