//! Chart lines of a strategy over a run of bars: [`Strategy::overlay`]
//! valued bar by bar, each from the bars up to and including it, and
//! tagged with the pane [`Strategy::overlay_panes`] puts it in.
//!
//! Display only, shared by the console's backtest chart and the live
//! dashboard: nothing here reaches a decision, the books or an order.

use crate::Strategy;
use bot_core::{Candle, Decimal, InstrumentId};
use serde::Serialize;

/// A pane under the price where a chart draws some of a strategy's lines
/// (an oscillator: RSI, MACD, stochastic), on its own scale. Lines named in
/// no pane are drawn over the price.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OscillatorPane {
    /// The pane's label (`rsi`, `macd`).
    pub name: &'static str,
    /// The [`Strategy::overlay`] lines drawn in it.
    pub lines: &'static [&'static str],
    /// Of those, the ones drawn as bars around zero (MACD's histogram).
    pub histograms: &'static [&'static str],
    /// Fixed horizontal levels the decision compares with (RSI 30 / 70),
    /// from the params.
    pub levels: Vec<Decimal>,
}

/// One line a strategy draws for an instrument, as a chart reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChartLine {
    pub instrument: String,
    /// The strategy's name for it (`sma`, `rsi`, `signal`, ...).
    pub name: &'static str,
    /// The oscillator pane it belongs in; `None` = over the price.
    pub pane: Option<&'static str>,
    /// That pane's fixed levels as decimal text (empty over the price).
    pub levels: Vec<String>,
    /// Drawn as bars around zero instead of a line.
    pub histogram: bool,
    /// (bar open ms, value as decimal text), oldest first; bars without a
    /// value yet (too little history) are left out.
    pub points: Vec<(i64, String)>,
}

/// `strategy`'s lines on `id` for the bars `all[range]`: each bar valued
/// with the bars of `all` up to and including it, at most `history_len`
/// of them (the history the strategy saw when deciding on that bar; bars
/// before the range count, as warm-up). A bar never sees a later one
/// (invariant 2). Lines come out in the order the strategy first names
/// them.
pub fn chart_lines(
    strategy: &dyn Strategy,
    id: &InstrumentId,
    all: &[&Candle],
    range: std::ops::Range<usize>,
    history_len: usize,
) -> Vec<ChartLine> {
    let panes = strategy.overlay_panes();
    let mut lines: Vec<ChartLine> = Vec::new();
    for t in range.start..range.end.min(all.len()) {
        let window = &all[(t + 1).saturating_sub(history_len.max(1))..=t];
        for (name, value) in strategy.overlay(id, window) {
            let at = (all[t].open_time.as_millis(), value.normalize().to_string());
            match lines.iter_mut().find(|l| l.name == name) {
                Some(l) => l.points.push(at),
                None => {
                    let pane = panes.iter().find(|p| p.lines.contains(&name));
                    lines.push(ChartLine {
                        instrument: id.to_string(),
                        name,
                        pane: pane.map(|p| p.name),
                        levels: pane
                            .map(|p| p.levels.iter().map(|l| l.normalize().to_string()).collect())
                            .unwrap_or_default(),
                        histogram: pane.is_some_and(|p| p.histograms.contains(&name)),
                        points: vec![at],
                    });
                }
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::test_support::candle;
    use crate::{Params, build};

    /// rsi_reversion, rsi_period 2, levels 30 / 70, closes 100 90 95 110:
    /// bar 2 (100 → 90 → 95: −10, +5) = 100·5/15 = 33.33…, bar 3 (90 → 95
    /// → 110: +5, +15) = 100; bars 0, 1 have too few closes. The line is
    /// tagged for the `rsi` pane with its levels. With history_len 2 no
    /// bar ever has the 3 closes it needs: nothing.
    #[test]
    fn oscillator_lines_carry_their_pane_and_levels() {
        let s = build(
            "rsi_reversion",
            &Params::from_toml(
                "coin = \"binance:BTCUSDT\"\nrsi_period = 2\noversold = \"30\"\noverbought = \"70\"\nquote_amount = \"100\"\nfee = \"0\"\nslippage_bps = \"0\"\n",
            )
            .unwrap(),
        )
        .unwrap();
        let bars: Vec<Candle> = ["100", "90", "95", "110"]
            .iter()
            .enumerate()
            .map(|(i, c)| candle(i as i64, c))
            .collect();
        let refs: Vec<&Candle> = bars.iter().collect();
        let id = bars[0].instrument.clone();
        let lines = chart_lines(s.as_ref(), &id, &refs, 0..4, 500);
        assert_eq!(lines.len(), 1);
        let l = &lines[0];
        assert_eq!((l.name, l.pane, l.histogram), ("rsi", Some("rsi"), false));
        assert_eq!(l.levels, vec!["30".to_owned(), "70".to_owned()]);
        let t2 = bars[2].open_time.as_millis();
        let t3 = bars[3].open_time.as_millis();
        assert_eq!(l.points.len(), 2);
        assert_eq!(l.points[0].0, t2);
        assert!(l.points[0].1.starts_with("33.3333"), "{}", l.points[0].1);
        assert_eq!(l.points[1], (t3, "100".to_owned()));
        assert!(chart_lines(s.as_ref(), &id, &refs, 0..4, 2).is_empty());
        // A range starting at bar 3 still sees bars 1, 2 as warm-up.
        let from3 = chart_lines(s.as_ref(), &id, &refs, 3..4, 500);
        assert_eq!(from3[0].points, vec![(t3, "100".to_owned())]);
    }

    /// Price lines (sma_trend) carry no pane, levels or histogram.
    #[test]
    fn price_lines_have_no_pane() {
        let s = build(
            "sma_trend",
            &Params::from_toml(
                "coin = \"binance:BTCUSDT\"\nsma_period = 2\nquote_amount = \"100\"\nfee = \"0\"\nslippage_bps = \"0\"\n",
            )
            .unwrap(),
        )
        .unwrap();
        let bars: Vec<Candle> = ["100", "110"]
            .iter()
            .enumerate()
            .map(|(i, c)| candle(i as i64, c))
            .collect();
        let refs: Vec<&Candle> = bars.iter().collect();
        let lines = chart_lines(s.as_ref(), &bars[0].instrument, &refs, 0..2, 500);
        assert_eq!(
            lines,
            vec![ChartLine {
                instrument: "binance:BTCUSDT".into(),
                name: "sma",
                pane: None,
                levels: vec![],
                histogram: false,
                points: vec![(bars[1].open_time.as_millis(), "105".into())],
            }]
        );
    }
}
