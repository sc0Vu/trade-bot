//! Backtest report: P&L, drawdown, trade stats and Sharpe, all `Decimal`
//! (invariant 1).
//!
//! The report keeps its own cash ledger, independent of the paper broker's
//! balance: it replays the fills, in order, against the candle stream, so
//! a broker that let an overspend through still shows up here.
//! Equity (cash plus holdings marked at each instrument's latest close) is
//! taken once per close time, after every candle and fill up to it.
//!
//! A perpetual buys nothing outright: its fills move "cash" (the wallet)
//! only by realized P&L and fees, funding settlements (`MarketEvent::
//! Funding`) by what they pay, and a settlement counts before every fill
//! settled at the first close time at or after it, as the broker sees it
//! (the feed delivers it before that candle, whose fills, stamped at its
//! open, may precede it on the clock: Binance stamps funding ms after the
//! hour), and equity counts its unrealized P&L at the latest
//! close (qty × close − entry notional), not its notional. A closed trade
//! is any fill that shrinks the position, liquidations included.
//!
//! A dividend (`CorpAction::Dividend`) is booked the same way as funding,
//! at its cut, before the fills settled at the first close after it: a
//! long receives its share, a short pays, into cash and realized P&L
//! ([`DividendTerms`], the broker's).

use bot_core::{
    Candle, Decimal, DividendTerms, Fee, Fill, Instrument, InstrumentId, MarketEvent, Notional,
    Position, Price, Side,
};
use engine::RunReport;
use rust_decimal::MathematicalOps;
use std::collections::HashMap;
use std::fmt;

/// Results of one backtest. Model output under the fill model's stated
/// assumptions, never a promise of live performance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub initial_cash: Notional,
    /// Cash plus holdings marked at the last close.
    pub final_equity: Notional,
    /// Profit closed out by sells, after fees (average-cost accounting).
    pub realized_pnl: Notional,
    /// Lowest cash balance after the fills of any one instant, starting at
    /// `initial_cash`. Fills sharing a timestamp are simultaneous (one
    /// open, several coins), so cash is read after all of them: the order
    /// the backtest replays coins in must not decide the figure. The
    /// broker refuses buys it can't cover,
    /// so this stays at or above zero; negative would mean quote spent
    /// that wasn't there, a broker bug this independent ledger exists to
    /// expose.
    pub min_cash: Notional,
    /// Largest fall from a running equity peak, as a fraction of that peak
    /// (`0.25` = 25%). The peak starts at `initial_cash`.
    pub max_drawdown: Decimal,
    /// Executions, buys and sells.
    pub fills: usize,
    /// Sells, each closing (part of) a position and realizing P&L.
    pub closed_trades: usize,
    /// Share of closed trades with positive realized P&L; `None` if none
    /// closed.
    pub win_rate: Option<Decimal>,
    /// Annualized Sharpe of per-bar equity returns, risk-free rate 0,
    /// sample standard deviation, × √(returns per year), counted from the
    /// equity curve itself: its steps over its span in 365-day years
    /// (24/7 at 1h: 8760; daily stock bars, closed weekends: ~252; RTH
    /// intraday: the hours the market trades). `None` with fewer than two
    /// returns, zero volatility or no span.
    pub sharpe: Option<Decimal>,
    /// [`sharpe`](Self::sharpe) of the returns in excess of a risk-free
    /// rate ([`Report::with_risk_free`]): what the strategy earned over
    /// idle cash in a bill. `None` until a rate is applied, or when the
    /// rate's history doesn't reach the run's start.
    pub excess_sharpe: Option<Decimal>,
    /// The risk-free series `excess_sharpe` was computed against.
    pub risk_free: Option<String>,
    /// Like `sharpe`, over the downside deviation only (√(Σ min(r, 0)² /
    /// n)): volatility from gains isn't counted as risk. `None` with no
    /// losing step.
    pub sortino: Option<Decimal>,
    /// Share of the equity curve's steps that ended holding a position
    /// worth at least the instrument's minimum notional at that close
    /// (dust doesn't count); `None` without steps.
    pub exposure: Option<Decimal>,
    /// Every fee paid, in quote: quote fees as charged, base fees at their
    /// fill price, third-asset fees at the value the broker gave. Slippage
    /// isn't in it: it is inside the fill prices.
    pub fees: Notional,
    pub rejected_signals: usize,
    /// The earn assumption the run was valued with, if any.
    pub earn: Option<EarnModel>,
    /// Interest from it, included in equity (simple, not reinvested).
    pub earn_interest: Notional,
    /// The rate idle cash was credited with ([`CashInterest`]), shown as
    /// `<series> × <share>`; `None`: cash earned nothing.
    pub cash_rate: Option<String>,
    /// Interest from it, included in equity (simple, not reinvested).
    pub cash_interest: Notional,
    /// Perpetual funding received (negative: paid), in realized P&L.
    pub funding: Notional,
    /// Dividends received (negative: paid by shorts), in realized P&L.
    pub dividends: Notional,
    /// Losses the venue absorbed at forced closes (insurance fund,
    /// negative balance protection), added back to cash: the fills say
    /// the account lost them, the broker's wallet says it didn't.
    pub forgiven: Notional,
    /// Compound annual growth of the equity curve, first to last point,
    /// in 365.25-day years: (last / first)^(1 / years) − 1. `None` under
    /// [`MIN_CAGR_DAYS`] (a month's luck raised to the 12th power reads as
    /// a strategy) or without a positive first point; equity at or below
    /// zero at the end = −1. Display only: the root is approximated
    /// (`exp(ln(x) / years)`, `MathematicalOps`), exact to ~1e-20.
    pub cagr: Option<Decimal>,
    /// CAGR / max drawdown: growth per unit of the worst fall. `None`
    /// without CAGR or at drawdown 0. Display only, like CAGR.
    pub calmar: Option<Decimal>,
    /// Longest time under water, in days: from a running peak until
    /// equity regains it (≥ the peak), or to the last point if it never
    /// does. The peak starts at `initial_cash` at the first point, as for
    /// [`max_drawdown`](Self::max_drawdown). 0 with no fall.
    pub longest_drawdown_days: Decimal,
    /// Gross realized gains / gross realized losses over closed trades
    /// (each closing fill's realized P&L, fees in it). `None` without a
    /// losing trade.
    pub profit_factor: Option<Decimal>,
    /// Mean realized P&L per closed trade; `None` if none closed.
    pub expectancy: Option<Notional>,
    /// Σ fill notional (both sides, `Instrument::notional` at the fill
    /// price) / mean equity over the curve's points, per 365.25-day year
    /// of the curve's span: 2 = the account's average value bought and
    /// sold back once a year. `None` with no span or mean equity ≤ 0.
    pub turnover: Option<Decimal>,
    /// One-day historical value at risk at 95%: the loss (fraction of the
    /// day's starting equity, positive = loss) that the worst 5% of daily
    /// returns reach, the k-th worst with k = ⌈0.05·n⌉, no interpolation.
    /// Daily = equity at each UTC day's last curve point, so the figure
    /// doesn't depend on the bar interval. `None` under
    /// [`MIN_VAR_DAYS`] daily returns. Past days only: no forecast.
    pub var_95: Option<Decimal>,
    /// Expected shortfall (CVaR) at 95%: mean loss of those k worst days.
    pub cvar_95: Option<Decimal>,
    /// Equity after each close time, oldest first: the series drawdown
    /// and Sharpe are computed from (for charts).
    pub equity_curve: Vec<(bot_core::Timestamp, Notional)>,
    /// Why the engine's kill switch ended the run early, if it did.
    pub killed: Option<String>,
    /// Each stretch a quote asset spent off its peg, with the cash the
    /// broker held in it ([`engine::DepegSpell`]), from the run.
    pub depegs: Vec<engine::DepegSpell>,
    /// Every fill in the order the ledger applied it, with what it
    /// realized and the order behind it (for charts and trade lists).
    pub trades: Vec<TradeLine>,
}

/// One fill as the report booked it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeLine {
    pub fill: Fill,
    /// Realized P&L of a fill that closed (part of) a position, fees in it
    /// (as [`Report::profit_factor`] counts it); `None` for one that opened
    /// or added.
    pub realized: Option<Notional>,
    /// The order it filled ([`engine::Placed`]: kind, the engine's own
    /// exit); `None` when the broker closed the position itself (a paper
    /// liquidation or CFD close-out, ids `liq-N`).
    pub order: Option<engine::Placed>,
}

impl TradeLine {
    /// A close the venue forced (liquidation, CFD close-out): no order of
    /// the run's behind it.
    pub fn forced_by_venue(&self) -> bool {
        self.order.is_none()
    }
}

/// The share of cash a run keeps in Simple Earn (`[earn] ratio`) and the
/// yearly rate assumed for it. Binance's rates move daily and their
/// history isn't published, so the rate is an assumption the backtest
/// states, never a measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EarnModel {
    /// In [0, 1).
    pub ratio: Decimal,
    /// Annual rate as a fraction (`0.05` = 5%), simple interest.
    pub apr: Decimal,
}

/// Interest a broker pays on idle cash, as a share of a market rate:
/// eToro pays some account tiers interest on their balance, most brokers
/// pay a cut of the bill rate. Which share any account gets isn't
/// measured: the report states it as an assumption. A report, never a
/// decision: the strategy can't see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CashInterest {
    /// Annual rates in percent by day (`tbill_3m`, `fed_funds`).
    pub rate: RiskFree,
    /// Share of the rate paid, in (0, 1].
    pub share: Decimal,
}

/// Milliseconds in a 365-day year: the APR's year.
const YEAR_MS: i64 = 365 * 86_400_000;
/// Milliseconds in a day.
const DAY_MS: i64 = 86_400_000;
/// Milliseconds in a 365.25-day year: CAGR's and turnover's year (calendar
/// years with leap days, so a run from one Jan 1 to the next counts 1).
const JULIAN_YEAR_MS: i64 = 36_525 * 864_000;
/// Shortest equity curve span, in days, [`Report::cagr`] is given for: a
/// quarter. Shorter, the compounding exponent (> 4) turns noise into a
/// headline figure.
pub const MIN_CAGR_DAYS: i64 = 90;

/// Fewest daily returns [`Report::var_95`] is computed from: with fewer,
/// the 5% tail is a single day picked by luck.
pub const MIN_VAR_DAYS: usize = 20;

impl Report {
    /// Builds the report from a finished run and the candles it replayed.
    pub fn compute(
        run: &RunReport,
        candles: &[Candle],
        instruments: &[Instrument],
        initial_cash: Notional,
    ) -> Self {
        Self::compute_with_earn(run, candles, instruments, initial_cash, None)
    }

    /// [`compute`](Self::compute), plus interest on the share of cash kept
    /// in Simple Earn: between two close times the earn share of the cash
    /// the ledger held after the earlier one's fills earns `apr` for the
    /// time between them. Simple interest, never reinvested or spent: it
    /// adds to equity (and so to drawdown and Sharpe), not to cash.
    pub fn compute_with_earn(
        run: &RunReport,
        candles: &[Candle],
        instruments: &[Instrument],
        initial_cash: Notional,
        earn: Option<EarnModel>,
    ) -> Self {
        Self::compute_full(run, candles, &[], instruments, initial_cash, earn)
    }

    /// [`compute_with_earn`](Self::compute_with_earn) with the run's other
    /// market events: funding settlements, splits and dividends among them
    /// are booked (module docs; dividends gross, see
    /// [`compute_with_dividends`](Self::compute_with_dividends)); the rest
    /// are ignored.
    pub fn compute_full(
        run: &RunReport,
        candles: &[Candle],
        events: &[MarketEvent],
        instruments: &[Instrument],
        initial_cash: Notional,
        earn: Option<EarnModel>,
    ) -> Self {
        Self::compute_with_dividends(
            run,
            candles,
            events,
            instruments,
            initial_cash,
            earn,
            DividendTerms::GROSS,
        )
    }

    /// [`compute_full`](Self::compute_full) booking each dividend as the
    /// broker did, under `terms`: at its cut, before the fills settled at
    /// the first close after it (as funding), into cash and realized P&L.
    pub fn compute_with_dividends(
        run: &RunReport,
        candles: &[Candle],
        events: &[MarketEvent],
        instruments: &[Instrument],
        initial_cash: Notional,
        earn: Option<EarnModel>,
        terms: DividendTerms,
    ) -> Self {
        Self::compute_with_cash(
            run,
            candles,
            events,
            instruments,
            initial_cash,
            earn,
            terms,
            None,
        )
    }

    /// [`compute_with_dividends`](Self::compute_with_dividends), crediting
    /// idle cash with `cash`: between two close times the ledger's positive
    /// cash after the earlier one's fills (less the share kept in Simple
    /// Earn, which earns `earn`'s rate instead) earns the rate in force at
    /// the earlier one × share for the time between them. Simple, never
    /// reinvested or spent: like earn interest it adds to equity, not cash.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_with_cash(
        run: &RunReport,
        candles: &[Candle],
        events: &[MarketEvent],
        instruments: &[Instrument],
        initial_cash: Notional,
        earn: Option<EarnModel>,
        terms: DividendTerms,
        cash: Option<&CashInterest>,
    ) -> Self {
        let by_id: HashMap<&InstrumentId, &Instrument> =
            instruments.iter().map(|i| (&i.id, i)).collect();
        let mut sorted: Vec<&Candle> = candles.iter().collect();
        sorted.sort_by(|a, b| (a.close_time, &a.instrument).cmp(&(b.close_time, &b.instrument)));

        let mut ledger = Ledger {
            cash: initial_cash,
            min_cash: initial_cash,
            positions: HashMap::new(),
            marks: HashMap::new(),
            closed: 0,
            wins: 0,
            funding: Notional::ZERO,
            dividends: Notional::ZERO,
            forgiven: Notional::ZERO,
            fees: Notional::ZERO,
            traded: Notional::ZERO,
            gains: Notional::ZERO,
            losses: Notional::ZERO,
            closed_pnl: Notional::ZERO,
            applied: Vec::new(),
        };
        let mut dividends: Vec<&bot_core::Dividend> = events
            .iter()
            .filter_map(|e| match e {
                MarketEvent::CorporateAction(bot_core::CorpAction::Dividend(d)) => Some(d),
                _ => None,
            })
            .collect();
        dividends.sort_by_key(|d| d.at);
        let mut dividends = dividends.into_iter().peekable();
        let mut funding: Vec<(bot_core::Timestamp, &InstrumentId, Decimal, Price)> = events
            .iter()
            .filter_map(|e| match e {
                MarketEvent::Funding {
                    instrument,
                    rate,
                    mark,
                    ts,
                } => Some((*ts, instrument, *rate, *mark)),
                _ => None,
            })
            .collect();
        funding.sort_by_key(|f| f.0);
        let mut funding = funding.into_iter().peekable();
        // Splits: applied to the ledger's position at their time, before
        // any fill after it (the broker did the same).
        let mut splits: Vec<&bot_core::Split> = events
            .iter()
            .filter_map(|e| match e {
                MarketEvent::CorporateAction(bot_core::CorpAction::Split(s)) => Some(s),
                _ => None,
            })
            .collect();
        splits.sort_by_key(|s| s.at);
        let mut splits = splits.into_iter().peekable();
        let mut fills = run.fills.iter().peekable();
        let placed: HashMap<&bot_core::OrderId, &engine::Placed> =
            run.placed.iter().map(|p| (&p.id, p)).collect();
        let mut trades = Vec::with_capacity(run.fills.len());
        let mut book = |f: &Fill, realized: Option<Notional>| {
            trades.push(TradeLine {
                fill: f.clone(),
                realized,
                order: placed.get(&f.order_id).map(|p| (*p).clone()),
            });
        };
        let mut forgiven = run.forgiven.iter().peekable();
        let mut equity = Vec::new();
        let mut curve = Vec::new();
        let mut exposed = 0usize;
        let mut interest = Notional::ZERO;
        let mut cash_interest = Notional::ZERO;
        let mut prev: Option<bot_core::Timestamp> = None;
        let mut i = 0;
        while i < sorted.len() {
            let t = sorted[i].close_time;
            if let (Some(e), Some(p)) = (earn, prev) {
                let years = Decimal::from(t.as_millis() - p.as_millis()) / Decimal::from(YEAR_MS);
                interest += ledger.cash * (e.ratio * e.apr * years);
            }
            if let (Some(c), Some(p)) = (cash, prev)
                && ledger.cash.is_positive()
                && let Some(rate) = c.rate.at(p)
            {
                let years = Decimal::from(t.as_millis() - p.as_millis()) / Decimal::from(YEAR_MS);
                let idle = ledger.cash * (Decimal::ONE - earn.map_or(Decimal::ZERO, |e| e.ratio));
                cash_interest += idle * (rate / Decimal::ONE_HUNDRED * c.share * years);
            }
            prev = Some(t);
            // Funding up to this close came before its candle (module docs).
            while let Some((_, id, rate, mark)) = funding.next_if(|f| f.0 <= t) {
                ledger.fund(id, rate, mark);
                ledger.instant_done();
            }
            // Dividends too: the broker held what it had settled by then.
            while let Some(d) = dividends.next_if(|d| d.at <= t) {
                ledger.dividend(d, &terms);
                ledger.instant_done();
            }
            while let Some(f) = fills.next_if(|f| f.ts <= t) {
                while let Some(s) = splits.next_if(|s| s.at <= f.ts) {
                    ledger.split(s);
                }
                if let Some(inst) = by_id.get(&f.instrument) {
                    book(f, ledger.apply(f, inst));
                }
                // What the venue absorbed at this forced close: the broker
                // stamped it with the liquidation fill.
                while let Some(g) =
                    forgiven.next_if(|g| g.at == f.ts && g.instrument == f.instrument)
                {
                    ledger.cash += g.amount;
                    ledger.forgiven += g.amount;
                }
                if fills.peek().is_none_or(|next| next.ts != f.ts) {
                    ledger.instant_done();
                }
            }
            while let Some(s) = splits.next_if(|s| s.at <= t) {
                ledger.split(s);
            }
            while i < sorted.len() && sorted[i].close_time == t {
                let c = sorted[i];
                // A bar opening before a split already applied (straddling
                // it) is marked as the engine saw it: on the new scale,
                // judged against the last mark.
                let reference = ledger.marks.get(&c.instrument).copied();
                let close = ledger
                    .applied
                    .iter()
                    .filter(|s| c.open_time < s.at)
                    .fold(c.clone(), |bar, s| s.adjust(&bar, reference))
                    .close;
                ledger.marks.insert(c.instrument.clone(), close);
                i += 1;
            }
            equity.push(ledger.equity(&by_id) + interest + cash_interest);
            curve.push(t);
            if ledger.exposed(&by_id) {
                exposed += 1;
            }
        }
        // Fills after the last candle can't happen (fills need a candle),
        // but apply any so the ledger is complete.
        for f in fills {
            if let Some(inst) = by_id.get(&f.instrument) {
                book(f, ledger.apply(f, inst));
            }
        }
        ledger.instant_done();

        let realized_pnl = ledger.positions.values().map(Position::realized_pnl).sum();
        let final_equity = ledger.equity(&by_id) + interest + cash_interest;
        let win_rate =
            (ledger.closed > 0).then(|| Decimal::from(ledger.wins) / Decimal::from(ledger.closed));
        let max_dd = max_drawdown(initial_cash, &equity);
        let cagr = cagr(&curve, &equity);
        let tail = tail_risk(&curve, &equity);
        Self {
            initial_cash,
            final_equity,
            realized_pnl,
            min_cash: ledger.min_cash,
            max_drawdown: max_dd,
            cagr,
            calmar: cagr.filter(|_| !max_dd.is_zero()).map(|c| c / max_dd),
            longest_drawdown_days: longest_drawdown_days(initial_cash, &curve, &equity),
            profit_factor: (!ledger.losses.is_zero())
                .then(|| ledger.gains.get() / ledger.losses.get().abs()),
            expectancy: (ledger.closed > 0)
                .then(|| Notional::new(ledger.closed_pnl.get() / Decimal::from(ledger.closed))),
            turnover: turnover(ledger.traded, &curve, &equity),
            var_95: tail.map(|t| t.0),
            cvar_95: tail.map(|t| t.1),
            fills: run.fills.len(),
            closed_trades: ledger.closed,
            win_rate,
            sharpe: sharpe(&equity, &curve),
            excess_sharpe: None,
            risk_free: None,
            sortino: sortino(&equity, &curve),
            exposure: (!equity.is_empty())
                .then(|| Decimal::from(exposed) / Decimal::from(equity.len())),
            fees: ledger.fees,
            rejected_signals: run.rejections.len(),
            earn,
            earn_interest: interest,
            cash_rate: cash.map(|c| format!("{} × {}", c.rate.name, c.share.normalize())),
            cash_interest,
            funding: ledger.funding,
            dividends: ledger.dividends,
            forgiven: ledger.forgiven,
            equity_curve: curve.into_iter().zip(equity).collect(),
            killed: run.killed.clone(),
            depegs: run.depegs.clone(),
            trades,
        }
    }
}

struct Ledger {
    cash: Notional,
    min_cash: Notional,
    positions: HashMap<InstrumentId, Position>,
    marks: HashMap<InstrumentId, Price>,
    closed: usize,
    wins: usize,
    funding: Notional,
    dividends: Notional,
    forgiven: Notional,
    fees: Notional,
    /// Σ notional of every fill.
    traded: Notional,
    /// Realized P&L of closing fills: positive ones summed, negative ones
    /// summed, all summed.
    gains: Notional,
    losses: Notional,
    closed_pnl: Notional,
    /// Splits applied so far.
    applied: Vec<bot_core::Split>,
}

impl Ledger {
    /// Units × ratio, money unchanged; the last mark onto the new scale.
    fn split(&mut self, s: &bot_core::Split) {
        if let Some(p) = self.positions.get_mut(&s.instrument) {
            p.apply_split(s.ratio);
        }
        if let Some(m) = self.marks.get_mut(&s.instrument) {
            *m = Price::new(m.get() / s.ratio);
        }
        self.applied.push(s.clone());
    }

    /// Holding anything worth its instrument's minimum notional at the
    /// last marks (dust is cash).
    fn exposed(&self, by_id: &HashMap<&InstrumentId, &Instrument>) -> bool {
        self.positions
            .iter()
            .any(|(id, p)| match (by_id.get(id), self.marks.get(id)) {
                (Some(inst), Some(mark)) if !p.is_flat() => {
                    inst.notional(bot_core::Qty::new(p.qty().get().abs()), *mark)
                        >= inst.min_notional
                }
                _ => false,
            })
    }

    fn dividend(&mut self, d: &bot_core::Dividend, terms: &DividendTerms) {
        if let Some(p) = self.positions.get_mut(&d.instrument) {
            let received = p.apply_dividend(d, terms);
            self.cash += received;
            self.dividends += received;
        }
    }

    fn fund(&mut self, id: &InstrumentId, rate: Decimal, mark: Price) {
        if let Some(p) = self.positions.get_mut(id) {
            let paid = p.apply_funding(rate, mark);
            self.cash += paid;
            self.funding += paid;
        }
    }

    /// Books `f`; what it realized if it closed (part of) a position.
    fn apply(&mut self, f: &Fill, inst: &Instrument) -> Option<Notional> {
        self.fees += match &f.fee {
            Fee::Quote(n) => *n,
            Fee::Base(q) => inst.notional(*q, f.price),
            Fee::Other { value, .. } => value.unwrap_or(Notional::ZERO),
        };
        self.traded += inst.notional(f.qty, f.price);
        if inst.is_margined() {
            let pos = self
                .positions
                .entry(f.instrument.clone())
                .or_insert_with(|| Position::flat(f.instrument.clone()));
            let (before, held) = (pos.realized_pnl(), pos.qty().get());
            if pos.apply(f, inst).is_err() {
                return None;
            }
            let realized = pos.realized_pnl() - before;
            self.cash += realized;
            // Against an open position: closes (part of) it.
            let closes = !held.is_zero() && held.is_sign_positive() == (f.side == Side::Sell);
            if closes {
                self.close(realized);
                return Some(realized);
            }
            return None;
        }
        let notional = inst.notional(f.qty, f.price);
        // A third-asset fee (BNB) valued in quote counts as a quote fee,
        // as positions count it (`Position::apply`).
        let quote_fee = match &f.fee {
            Fee::Quote(n) | Fee::Other { value: Some(n), .. } => *n,
            Fee::Base(_) | Fee::Other { value: None, .. } => Notional::ZERO,
        };
        let pos = self
            .positions
            .entry(f.instrument.clone())
            .or_insert_with(|| Position::flat(f.instrument.clone()));
        let before = pos.realized_pnl();
        // The broker already applied this fill to its own position, so it
        // can't fail here; if it somehow does, cash is left untouched too.
        if pos.apply(f, inst).is_err() {
            return None;
        }
        match f.side {
            Side::Buy => {
                self.cash -= notional + quote_fee;
                None
            }
            Side::Sell => {
                self.cash += notional - quote_fee;
                let realized = pos.realized_pnl() - before;
                self.close(realized);
                Some(realized)
            }
        }
    }

    /// A closed trade that realized `realized`.
    fn close(&mut self, realized: Notional) {
        self.closed += 1;
        self.closed_pnl += realized;
        if realized.is_positive() {
            self.wins += 1;
            self.gains += realized;
        } else if realized.is_negative() {
            self.losses += realized;
        }
    }

    /// Every fill of one instant is applied: cash as of now counts.
    fn instant_done(&mut self) {
        self.min_cash = self.min_cash.min(self.cash);
    }

    fn equity(&self, by_id: &HashMap<&InstrumentId, &Instrument>) -> Notional {
        let held: Notional = self
            .positions
            .iter()
            .filter_map(|(id, p)| {
                let mark = self.marks.get(id)?;
                let inst = by_id.get(id)?;
                let value = inst.notional(p.qty(), *mark);
                Some(if inst.is_margined() {
                    value - p.cost_basis()
                } else {
                    value
                })
            })
            .sum();
        self.cash + held
    }
}

fn max_drawdown(initial: Notional, equity: &[Notional]) -> Decimal {
    let mut peak = initial;
    let mut worst = Decimal::ZERO;
    for &e in equity {
        if e > peak {
            peak = e;
        }
        if peak.is_positive() {
            worst = worst.max((peak - e) / peak);
        }
    }
    worst
}

/// [`Report::cagr`]: first to last point of the curve.
fn cagr(curve: &[bot_core::Timestamp], equity: &[Notional]) -> Option<Decimal> {
    let (t0, t1) = (curve.first()?, curve.last()?);
    let (e0, e1) = (equity.first()?.get(), equity.last()?.get());
    let span = t1.as_millis() - t0.as_millis();
    if span < MIN_CAGR_DAYS * DAY_MS || !e0.is_sign_positive() || e0.is_zero() {
        return None;
    }
    if !e1.is_sign_positive() || e1.is_zero() {
        return Some(-Decimal::ONE);
    }
    let years = Decimal::from(span) / Decimal::from(JULIAN_YEAR_MS);
    Some((e1 / e0).checked_ln()?.checked_div(years)?.checked_exp()? - Decimal::ONE)
}

/// [`Report::longest_drawdown_days`].
fn longest_drawdown_days(
    initial: Notional,
    curve: &[bot_core::Timestamp],
    equity: &[Notional],
) -> Decimal {
    let Some(&start) = curve.first() else {
        return Decimal::ZERO;
    };
    let (mut peak, mut since) = (initial, start);
    let (mut longest, mut under) = (0i64, false);
    for (&t, &e) in curve.iter().zip(equity) {
        // Under water up to this point, or out of it right here: either
        // way the stretch since the peak counts this far.
        if under || e < peak {
            longest = longest.max(t.as_millis() - since.as_millis());
        }
        under = e < peak;
        if !under {
            peak = e;
            since = t;
        }
    }
    Decimal::from(longest) / Decimal::from(DAY_MS)
}

/// [`Report::var_95`] and [`Report::cvar_95`] from the curve's daily
/// returns (each UTC day's last point; a day without a point is skipped,
/// its move lands in the next day's return).
fn tail_risk(curve: &[bot_core::Timestamp], equity: &[Notional]) -> Option<(Decimal, Decimal)> {
    let mut closes: Vec<Notional> = Vec::new();
    let mut last_day = None;
    for (t, &e) in curve.iter().zip(equity) {
        let day = t.as_millis().div_euclid(DAY_MS);
        if last_day == Some(day) {
            if let Some(c) = closes.last_mut() {
                *c = e;
            }
        } else {
            closes.push(e);
            last_day = Some(day);
        }
    }
    let mut r = returns(&closes);
    if r.len() < MIN_VAR_DAYS {
        return None;
    }
    r.sort();
    // k = ⌈0.05·n⌉ = ⌈n / 20⌉.
    let k = r.len().div_ceil(20);
    let worst = &r[..k];
    let var = -worst[k - 1];
    let cvar = -(worst.iter().sum::<Decimal>() / Decimal::from(k));
    Some((var, cvar))
}

/// [`Report::turnover`].
fn turnover(
    traded: Notional,
    curve: &[bot_core::Timestamp],
    equity: &[Notional],
) -> Option<Decimal> {
    let (t0, t1) = (curve.first()?, curve.last()?);
    let span = t1.as_millis() - t0.as_millis();
    let mean = equity.iter().map(|e| e.get()).sum::<Decimal>() / Decimal::from(equity.len());
    (span > 0 && mean.is_sign_positive() && !mean.is_zero())
        .then(|| traded.get() / mean * Decimal::from(JULIAN_YEAR_MS) / Decimal::from(span))
}

/// Equity samples per 365-day year: steps of `curve` over its span. A
/// market that never closes gives one per bar interval; one that closes
/// (stocks: nights, weekends) only the bars it really has, so its Sharpe
/// isn't scaled as if it traded around the clock.
fn steps_per_year(curve: &[bot_core::Timestamp]) -> Option<Decimal> {
    let (first, last) = (curve.first()?, curve.last()?);
    let span = last.as_millis() - first.as_millis();
    (span > 0)
        .then(|| Decimal::from(curve.len() - 1) * Decimal::from(YEAR_MS) / Decimal::from(span))
}

/// Per-step simple returns of `equity` (a step from zero or less is
/// skipped: no return defined).
fn returns(equity: &[Notional]) -> Vec<Decimal> {
    equity
        .windows(2)
        .filter(|w| w[0].is_positive())
        .map(|w| w[1] / w[0] - Decimal::ONE)
        .collect()
}

/// Mean over sample sd of `returns`, × √(steps per year of `curve`).
fn annualized_ratio(returns: &[Decimal], curve: &[bot_core::Timestamp]) -> Option<Decimal> {
    if returns.len() < 2 {
        return None;
    }
    let n = Decimal::from(returns.len());
    let mean = returns.iter().sum::<Decimal>() / n;
    let var = returns
        .iter()
        .map(|r| (*r - mean) * (*r - mean))
        .sum::<Decimal>()
        / (n - Decimal::ONE);
    let sd = var.sqrt()?;
    if sd.is_zero() {
        return None;
    }
    Some(mean / sd * steps_per_year(curve)?.sqrt()?)
}

fn sharpe(equity: &[Notional], curve: &[bot_core::Timestamp]) -> Option<Decimal> {
    annualized_ratio(&returns(equity), curve)
}

/// Mean return over the downside deviation √(Σ min(r, 0)² / n), ×
/// √(steps per year).
fn sortino(equity: &[Notional], curve: &[bot_core::Timestamp]) -> Option<Decimal> {
    let r = returns(equity);
    if r.len() < 2 {
        return None;
    }
    let n = Decimal::from(r.len());
    let mean = r.iter().sum::<Decimal>() / n;
    let down = r
        .iter()
        .map(|x| (*x).min(Decimal::ZERO) * (*x).min(Decimal::ZERO))
        .sum::<Decimal>()
        / n;
    let dd = down.sqrt()?;
    if dd.is_zero() {
        return None;
    }
    Some(mean / dd * steps_per_year(curve)?.sqrt()?)
}

/// How a run moved with a benchmark run ([`Report::versus`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Relative {
    /// cov(s, b) / var(b): the run's return per unit of the benchmark's.
    /// Near 1 with correlation near 1 = the benchmark, repackaged.
    pub beta: Decimal,
    /// cov(s, b) / (sd(s)·sd(b)), in [−1, 1]. Both rounded to 12 places.
    pub correlation: Decimal,
    /// Returns compared.
    pub steps: usize,
}

impl Report {
    /// Beta and correlation of this run's per-step returns against
    /// `benchmark`'s, over the close times both equity curves have (a
    /// return = from one shared time to the next). `None` with fewer than
    /// two such returns, or either side constant.
    pub fn versus(&self, benchmark: &Report) -> Option<Relative> {
        let theirs: HashMap<bot_core::Timestamp, Notional> =
            benchmark.equity_curve.iter().copied().collect();
        let both: Vec<(Notional, Notional)> = self
            .equity_curve
            .iter()
            .filter_map(|(t, e)| theirs.get(t).map(|b| (*e, *b)))
            .collect();
        let pairs: Vec<(Decimal, Decimal)> = both
            .windows(2)
            .filter(|w| w[0].0.is_positive() && w[0].1.is_positive())
            .map(|w| {
                (
                    w[1].0 / w[0].0 - Decimal::ONE,
                    w[1].1 / w[0].1 - Decimal::ONE,
                )
            })
            .collect();
        if pairs.len() < 2 {
            return None;
        }
        let n = Decimal::from(pairs.len());
        let (ms, mb) = (
            pairs.iter().map(|p| p.0).sum::<Decimal>() / n,
            pairs.iter().map(|p| p.1).sum::<Decimal>() / n,
        );
        let (mut cov, mut vs, mut vb) = (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
        for (s, b) in &pairs {
            cov += (*s - ms) * (*b - mb);
            vs += (*s - ms) * (*s - ms);
            vb += (*b - mb) * (*b - mb);
        }
        if vs.is_zero() || vb.is_zero() {
            return None;
        }
        // Rounded to 12 places: Decimal division leaves noise in the 28th
        // digit, which once put a perfect correlation above 1.
        let correlation = (cov / (vs * vb).sqrt()?)
            .round_dp(12)
            .clamp(-Decimal::ONE, Decimal::ONE);
        Some(Relative {
            beta: (cov / vb).round_dp(12),
            correlation,
            steps: pairs.len(),
        })
    }
}

/// A risk-free rate's history: annual rates in percent (as FRED's
/// `DTB3` publishes them), by the UTC day they describe, oldest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RiskFree {
    /// Shown with the result (`tbill_3m`).
    pub name: String,
    pub daily: Vec<(bot_core::Timestamp, Decimal)>,
}

impl RiskFree {
    /// The rate in force at `t`: the newest day at or before it. A report,
    /// not a decision: the day's own rate, no publication delay.
    fn at(&self, t: bot_core::Timestamp) -> Option<Decimal> {
        let i = self.daily.partition_point(|(d, _)| *d <= t);
        i.checked_sub(1).map(|i| self.daily[i].1)
    }
}

impl Report {
    /// Adds [`excess_sharpe`](Self::excess_sharpe) against `rf`: each
    /// step's return less the rate in force at its start, simple, for its
    /// length (rate% / 100 × step / 365 days). `None` when `rf` has no
    /// rate at the curve's start.
    pub fn with_risk_free(mut self, rf: &RiskFree) -> Self {
        self.risk_free = Some(rf.name.clone());
        let curve: Vec<bot_core::Timestamp> = self.equity_curve.iter().map(|c| c.0).collect();
        let mut excess = Vec::new();
        for w in self.equity_curve.windows(2) {
            let ((t0, e0), (t1, e1)) = (w[0], w[1]);
            if !e0.is_positive() {
                continue;
            }
            let Some(rate) = rf.at(t0) else {
                self.excess_sharpe = None;
                return self;
            };
            let years = Decimal::from(t1.as_millis() - t0.as_millis()) / Decimal::from(YEAR_MS);
            excess.push(e1 / e0 - Decimal::ONE - rate / Decimal::ONE_HUNDRED * years);
        }
        self.excess_sharpe = annualized_ratio(&excess, &curve);
        self
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pct = |d: Decimal| format!("{}%", (d * Decimal::ONE_HUNDRED).round_dp(2));
        writeln!(
            f,
            "initial cash     {}",
            self.initial_cash.get().round_dp(8)
        )?;
        writeln!(
            f,
            "final equity     {}",
            self.final_equity.get().round_dp(8)
        )?;
        writeln!(
            f,
            "realized P&L     {}",
            self.realized_pnl.get().round_dp(8)
        )?;
        writeln!(f, "min cash         {}", self.min_cash.get().round_dp(8))?;
        writeln!(f, "max drawdown     {}", pct(self.max_drawdown))?;
        writeln!(f, "fills            {}", self.fills)?;
        writeln!(f, "closed trades    {}", self.closed_trades)?;
        writeln!(
            f,
            "win rate         {}",
            self.win_rate.map_or("n/a".into(), pct)
        )?;
        let ratio = |r: Option<Decimal>| r.map_or("n/a".into(), |s| s.round_dp(4).to_string());
        writeln!(f, "sharpe (ann.)    {}", ratio(self.sharpe))?;
        if let Some(rf) = &self.risk_free {
            writeln!(f, "sharpe over {rf}  {}", ratio(self.excess_sharpe))?;
        }
        writeln!(f, "sortino (ann.)   {}", ratio(self.sortino))?;
        writeln!(
            f,
            "CAGR             {}",
            self.cagr.map_or("n/a".into(), pct)
        )?;
        writeln!(f, "calmar           {}", ratio(self.calmar))?;
        writeln!(
            f,
            "longest drawdown {} days",
            self.longest_drawdown_days.round_dp(1)
        )?;
        writeln!(f, "profit factor    {}", ratio(self.profit_factor))?;
        writeln!(
            f,
            "expectancy       {}",
            self.expectancy
                .map_or("n/a".into(), |e| e.get().round_dp(8).to_string())
        )?;
        writeln!(
            f,
            "turnover (ann.)  {}",
            self.turnover
                .map_or("n/a".into(), |t| format!("{}x", t.round_dp(2)))
        )?;
        writeln!(
            f,
            "VaR 95% (1 day)  {}",
            self.var_95.map_or("n/a".into(), pct)
        )?;
        writeln!(
            f,
            "CVaR 95% (1 day) {}",
            self.cvar_95.map_or("n/a".into(), pct)
        )?;
        writeln!(
            f,
            "time in market   {}",
            self.exposure.map_or("n/a".into(), pct)
        )?;
        writeln!(f, "fees paid        {}", self.fees.get().round_dp(8))?;
        write!(f, "rejected signals {}", self.rejected_signals)?;
        if !self.funding.is_zero() {
            write!(f, "\nfunding          {}", self.funding.get().round_dp(8))?;
        }
        if !self.dividends.is_zero() {
            write!(f, "\ndividends        {}", self.dividends.get().round_dp(8))?;
        }
        if !self.forgiven.is_zero() {
            write!(
                f,
                "\nloss absorbed    {} (by the venue at forced closes: insurance fund, negative balance protection)",
                self.forgiven.get().round_dp(8)
            )?;
        }
        if let Some(e) = self.earn {
            write!(
                f,
                "\nearn interest    {} ({} of cash in Simple Earn at an assumed APR of {})",
                self.earn_interest.get().round_dp(8),
                pct(e.ratio),
                pct(e.apr)
            )?;
        }
        if let Some(rate) = &self.cash_rate {
            write!(
                f,
                "\ncash interest    {} (idle cash at {rate}: an assumption, not measured)",
                self.cash_interest.get().round_dp(8)
            )?;
        }
        if let Some(why) = &self.killed {
            write!(
                f,
                "\nkill switch      tripped: {why}; the rest of the period wasn't traded"
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{HOUR, btcusdt, candle};
    use bot_core::AssetClass;
    use bot_core::{FillSpec, Liquidity, OrderId, Qty, Timestamp};
    use rust_decimal_macros::dec;

    fn fill(side: Side, qty: Decimal, price: Decimal, fee: Decimal, ts: i64) -> Fill {
        Fill::new(FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: btcusdt().id.clone(),
            side,
            qty: Qty::new(qty),
            price: Price::new(price),
            fee: Fee::Quote(Notional::new(fee)),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(ts),
        })
        .unwrap()
    }

    /// Each fill is listed in ledger order with what it realized (the
    /// known-input case: the sell realizes 5·(120 − 100) − 0.5 − 0.6 =
    /// 98.9, the buy nothing) and the order behind it: `o-1` placed as a
    /// stop by the strategy; a fill under an id the run never placed (a
    /// paper liquidation's `liq-1`) is the venue's own close.
    #[test]
    fn trades_carry_realized_and_their_order() {
        let id = btcusdt().id.clone();
        let candles = vec![
            candle(&id, 0, ["100", "100", "100", "100"]),
            candle(&id, 1, ["100", "110", "100", "110"]),
            candle(&id, 2, ["110", "110", "90", "90"]),
            candle(&id, 3, ["120", "120", "120", "120"]),
        ];
        let stop = engine::Placed {
            id: OrderId::new("o-1").unwrap(),
            kind: bot_core::OrderKind::StopMarket {
                stop: Price::new(dec!(100)),
            },
            reduce_only: false,
            exit: None,
        };
        let mut sell = fill(Side::Sell, dec!(5), dec!(120), dec!(0.6), 3 * HOUR);
        sell = Fill::new(bot_core::FillSpec {
            order_id: OrderId::new("liq-1").unwrap(),
            ..(*sell).clone()
        })
        .unwrap();
        let run = RunReport {
            fills: vec![fill(Side::Buy, dec!(5), dec!(100), dec!(0.5), HOUR), sell],
            placed: vec![stop.clone()],
            ..Default::default()
        };
        let r = Report::compute(&run, &candles, &[btcusdt()], Notional::new(dec!(1000)));
        let got: Vec<(Side, Option<Notional>, Option<engine::Placed>, bool)> = r
            .trades
            .iter()
            .map(|t| {
                (
                    t.fill.side,
                    t.realized,
                    t.order.clone(),
                    t.forced_by_venue(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (Side::Buy, None, Some(stop), false),
                (Side::Sell, Some(Notional::new(dec!(98.9))), None, true),
            ]
        );
    }

    /// Known-input regression test (CLAUDE.md DoD): fixed candles and fills,
    /// expected values worked by hand.
    ///
    /// Closes: c0 100, c1 110, c2 90, c3 120. Cash 1000.
    ///   buy  5 @ 100, fee 0.5 at c1 open -> cash 1000 - 500 - 0.5 = 499.5
    ///   sell 5 @ 120, fee 0.6 at c3 open -> cash 499.5 + 600 - 0.6 = 1098.9
    /// Equity at closes: 1000, 499.5 + 5*110 = 1049.5, 499.5 + 5*90 = 949.5,
    /// 1098.9.
    /// Realized = 599.4 - 500.5 = 98.9 = final - initial (cross-check).
    /// Max drawdown = (1049.5 - 949.5) / 1049.5 = 100 / 1049.5.
    /// Returns: 0.0495, -100/1049.5, 149.4/949.5; Sharpe is mean over
    /// sample sd, times sqrt(8760). Long-division values below were checked
    /// with Python's `decimal` module at 28 digits.
    #[test]
    fn report_on_known_input() {
        let id = btcusdt().id.clone();
        let candles = vec![
            candle(&id, 0, ["100", "100", "100", "100"]),
            candle(&id, 1, ["100", "110", "100", "110"]),
            candle(&id, 2, ["110", "110", "90", "90"]),
            candle(&id, 3, ["120", "120", "120", "120"]),
        ];
        let run = RunReport {
            events: 4,
            fills: vec![
                fill(Side::Buy, dec!(5), dec!(100), dec!(0.5), HOUR),
                fill(Side::Sell, dec!(5), dec!(120), dec!(0.6), 3 * HOUR),
            ],
            rejections: vec![],
            positions: vec![],
            ..Default::default()
        };
        let r = Report::compute(&run, &candles, &[btcusdt()], Notional::new(dec!(1000)));

        assert_eq!(r.final_equity, Notional::new(dec!(1098.9)));
        assert_eq!(r.realized_pnl, Notional::new(dec!(98.9)));
        // Cash 1000 -> 499.5 after the buy -> 1098.9 after the sell.
        assert_eq!(r.min_cash, Notional::new(dec!(499.5)));
        assert_eq!(r.max_drawdown, dec!(100) / dec!(1049.5));
        assert_eq!(r.max_drawdown.round_dp(10), dec!(0.0952834683));
        assert_eq!(r.fills, 2);
        assert_eq!(r.closed_trades, 1);
        assert_eq!(r.win_rate, Some(dec!(1)));
        assert_eq!(r.sharpe.unwrap().round_dp(6), SHARPE);
        // Fees 0.5 + 0.6; holding at c1 and c2 of 4 closes.
        assert_eq!(r.fees, Notional::new(dec!(1.1)));
        assert_eq!(r.exposure, Some(dec!(0.5)));
        // Downside deviation √((100/1049.5)² / 3) = 0.0550119…; mean over it
        // × √8760 = 63.269167 (Python decimal, 40 digits).
        assert_eq!(r.sortino.unwrap().round_dp(6), dec!(63.269167));
        assert_eq!((r.excess_sharpe, r.risk_free.as_deref()), (None, None));
        // Three hours: too short for CAGR, so no Calmar either. Peak
        // 1049.5 at c1, under at c2, regained at c3: 2 hours = 2/24 days.
        // No losing trade: no profit factor; one trade realizing 98.9.
        // Turnover: fills 500 + 600 over mean equity 4097.9 / 4, × 8766/3
        // (years of 365.25 days in 3 hours) = 3137.411845 (Python decimal).
        assert_eq!((r.cagr, r.calmar), (None, None));
        assert_eq!(r.longest_drawdown_days, dec!(2) / dec!(24));
        assert_eq!(r.profit_factor, None);
        assert_eq!(r.expectancy, Some(Notional::new(dec!(98.9))));
        assert_eq!(r.turnover.unwrap().round_dp(6), dec!(3137.411845));
        // A bill at 8.76% costs 0.00001 an hour: mean 0.0371775010819…
        // over the same sd × √8760 = 27.449623.
        let rf = RiskFree {
            name: "tbill_3m".into(),
            daily: vec![(bot_core::Timestamp::from_millis(0), dec!(8.76))],
        };
        let with = r.clone().with_risk_free(&rf);
        assert_eq!(with.excess_sharpe.unwrap().round_dp(6), dec!(27.449623));
        assert_eq!(with.risk_free.as_deref(), Some("tbill_3m"));
        // A rate history starting after the run can't price its start.
        let late = RiskFree {
            daily: vec![(bot_core::Timestamp::from_millis(HOUR), dec!(8.76))],
            ..rf
        };
        assert_eq!(r.with_risk_free(&late).excess_sharpe, None);
    }

    /// A buy whose fee was paid in BNB, valued at 0.5 quote: cash 1000 −
    /// 500 − 0.5 = 499.5 (the fee counts like a quote fee, as positions
    /// count it); equity at c1's close 499.5 + 5·110 = 1049.5.
    #[test]
    fn a_third_asset_fee_costs_its_quote_value() {
        let id = btcusdt().id.clone();
        let candles = vec![
            candle(&id, 0, ["100", "100", "100", "100"]),
            candle(&id, 1, ["100", "110", "100", "110"]),
        ];
        let bnb = Fill::new(FillSpec {
            fee: Fee::Other {
                asset: bot_core::Asset::new("BNB").unwrap(),
                amount: Qty::new(dec!(0.001)),
                value: Some(Notional::new(dec!(0.5))),
            },
            ..fill(Side::Buy, dec!(5), dec!(100), dec!(0), HOUR).into()
        })
        .unwrap();
        let run = RunReport {
            fills: vec![bnb],
            ..Default::default()
        };
        let r = Report::compute(&run, &candles, &[btcusdt()], Notional::new(dec!(1000)));
        assert_eq!(r.min_cash, Notional::new(dec!(499.5)));
        assert_eq!(r.final_equity, Notional::new(dec!(1049.5)));
        assert_eq!(r.fees, Notional::new(dec!(0.5)));
    }

    /// Annualizing counts the bars the curve really has: 24/7 hourly =
    /// 8760 a year (the old fixed rule, unchanged); daily bars Mon–Fri,
    /// Mon 1 → Fri 12 (10 closes, 9 steps over 11 days) = 9·365/11 =
    /// 298.63… a year, not 365. Same returns → Sharpe scaled by
    /// √(298.63/365).
    #[test]
    fn sharpe_is_annualized_by_the_bars_the_market_has() {
        use bot_core::Timestamp;
        const DAY: i64 = 86_400_000;
        let hourly: Vec<Timestamp> = (0..4).map(|h| Timestamp::from_millis(h * HOUR)).collect();
        assert_eq!(steps_per_year(&hourly), Some(dec!(8760)));
        let weekdays: Vec<Timestamp> = [0, 1, 2, 3, 4, 7, 8, 9, 10, 11]
            .iter()
            .map(|d| Timestamp::from_millis(d * DAY))
            .collect();
        assert_eq!(
            steps_per_year(&weekdays),
            Some(dec!(9) * dec!(365) / dec!(11))
        );
        assert_eq!(steps_per_year(&weekdays[..1]), None);
        let equity: Vec<Notional> = [
            "100", "101", "99", "102", "103", "101", "104", "103", "105", "106",
        ]
        .iter()
        .map(|e| Notional::new(e.parse().unwrap()))
        .collect();
        let daily_247: Vec<Timestamp> = (0..10).map(|d| Timestamp::from_millis(d * DAY)).collect();
        let (s5, s7) = (
            sharpe(&equity, &weekdays).unwrap(),
            sharpe(&equity, &daily_247).unwrap(),
        );
        let want = (dec!(9) / dec!(11)).sqrt().unwrap();
        assert_eq!((s5 / s7).round_dp(12), want.round_dp(12));
    }

    /// See `report_on_known_input`: mean 0.0371875010819..., sample sd
    /// 0.1267639802783..., times sqrt(8760) = 93.5947... -> 27.457006.
    const SHARPE: Decimal = dec!(27.457006);

    #[test]
    fn no_trades_no_ratios() {
        let id = btcusdt().id.clone();
        let candles = vec![
            candle(&id, 0, ["1", "1", "1", "1"]),
            candle(&id, 1, ["1", "1", "1", "1"]),
        ];
        let r = Report::compute(
            &RunReport::default(),
            &candles,
            &[btcusdt()],
            Notional::new(dec!(1000)),
        );
        assert_eq!(r.final_equity, Notional::new(dec!(1000)));
        assert_eq!(r.min_cash, Notional::new(dec!(1000)));
        assert_eq!(r.max_drawdown, Decimal::ZERO);
        assert_eq!(r.win_rate, None);
        assert_eq!(r.sharpe, None);
    }

    /// Benchmark returns +10%, −10%, +10%. A run doubling each (+20, −20,
    /// +20) has beta 2, correlation 1; one mirroring it beta −1,
    /// correlation −1; one going +10, 0, +10 deviates from its mean by
    /// exactly half the benchmark's deviations: beta 0.5, correlation 1.
    /// A close time the benchmark lacks is skipped, not interpolated.
    #[test]
    fn versus_a_benchmark_is_beta_and_correlation_of_returns() {
        let id = btcusdt().id.clone();
        let flat = Report::compute(
            &RunReport::default(),
            &[candle(&id, 0, ["1", "1", "1", "1"])],
            &[btcusdt()],
            Notional::new(dec!(100)),
        );
        let curve = |points: &[(i64, Decimal)]| Report {
            equity_curve: points
                .iter()
                .map(|(t, e)| (bot_core::Timestamp::from_millis(*t), Notional::new(*e)))
                .collect(),
            ..flat.clone()
        };
        let bench = curve(&[
            (0, dec!(100)),
            (1, dec!(110)),
            (2, dec!(99)),
            (3, dec!(108.9)),
        ]);
        let double = curve(&[
            (0, dec!(100)),
            (1, dec!(120)),
            (2, dec!(96)),
            (3, dec!(115.2)),
        ]);
        let r = double.versus(&bench).unwrap();
        assert_eq!((r.beta, r.correlation, r.steps), (dec!(2), dec!(1), 3));
        let mirror = curve(&[
            (0, dec!(100)),
            (1, dec!(90)),
            (2, dec!(99)),
            (3, dec!(89.1)),
        ]);
        let r = mirror.versus(&bench).unwrap();
        assert_eq!((r.beta, r.correlation), (dec!(-1), dec!(-1)));
        let half = curve(&[
            (0, dec!(100)),
            (1, dec!(110)),
            (2, dec!(110)),
            (5, dec!(1)),
            (3, dec!(121)),
        ]);
        let r = half.versus(&bench).unwrap();
        assert_eq!((r.beta, r.correlation, r.steps), (dec!(0.5), dec!(1), 3));
        assert_eq!(
            bench.versus(&curve(&[(0, dec!(100)), (1, dec!(110))])),
            None
        );
    }

    /// Buying 20 @ 100 with 1000 cash spends 2000: cash -1000. The ledger
    /// doesn't trust the broker to have refused it, so it must expose it.
    #[test]
    fn overspend_shows_as_negative_min_cash() {
        let id = btcusdt().id.clone();
        let candles: Vec<Candle> = (0..2)
            .map(|i| candle(&id, i, ["100", "100", "100", "100"]))
            .collect();
        let run = RunReport {
            fills: vec![fill(Side::Buy, dec!(20), dec!(100), dec!(0), HOUR)],
            ..RunReport::default()
        };
        let r = Report::compute(&run, &candles, &[btcusdt()], Notional::new(dec!(1000)));
        assert_eq!(r.min_cash, Notional::new(dec!(-1000)));
    }

    /// Holding 10 @ 100 with cash 0, one open fills a buy of 5 @ 100 and a
    /// sell of the 10 @ 100 (a rotation into another coin, here one coin
    /// for brevity) in that order. Between them cash is -500, but they are
    /// one instant: cash goes 0 -> 500, never below 0.
    #[test]
    fn fills_of_one_instant_count_together() {
        let id = btcusdt().id.clone();
        let candles: Vec<Candle> = (0..3)
            .map(|i| candle(&id, i, ["100", "100", "100", "100"]))
            .collect();
        let run = RunReport {
            fills: vec![
                fill(Side::Buy, dec!(10), dec!(100), dec!(0), HOUR),
                fill(Side::Buy, dec!(5), dec!(100), dec!(0), 2 * HOUR),
                fill(Side::Sell, dec!(10), dec!(100), dec!(0), 2 * HOUR),
            ],
            ..RunReport::default()
        };
        let r = Report::compute(&run, &candles, &[btcusdt()], Notional::new(dec!(1000)));
        assert_eq!(r.min_cash, Notional::ZERO);
        assert_eq!(r.final_equity, Notional::new(dec!(1000)));
    }

    #[test]
    fn losing_sell_counts_against_win_rate() {
        let id = btcusdt().id.clone();
        let candles: Vec<Candle> = (0..4)
            .map(|i| candle(&id, i, ["100", "100", "100", "100"]))
            .collect();
        let run = RunReport {
            fills: vec![
                fill(Side::Buy, dec!(2), dec!(100), dec!(0), HOUR),
                fill(Side::Sell, dec!(1), dec!(110), dec!(0), 2 * HOUR),
                fill(Side::Sell, dec!(1), dec!(90), dec!(0), 3 * HOUR),
            ],
            ..RunReport::default()
        };
        let r = Report::compute(&run, &candles, &[btcusdt()], Notional::new(dec!(1000)));
        assert_eq!(r.closed_trades, 2);
        assert_eq!(r.win_rate, Some(dec!(0.5)));
        assert_eq!(r.realized_pnl, Notional::ZERO);
        // +10 and −10: gains / losses 1, mean P&L 0.
        assert_eq!(r.profit_factor, Some(dec!(1)));
        assert_eq!(r.expectancy, Some(Notional::ZERO));
    }

    /// 41 daily closes (40 daily returns → k = ⌈40/20⌉ = 2): equity 100
    /// every day except day 10 at 95 (100 → 95 = −5%) and day 20 at 97
    /// (−3%); the recoveries are gains, the rest 0. Day 5 also has an
    /// earlier point at 50 that day's later 100 replaces (only a day's last
    /// point counts). VaR = 3%, CVaR = (5 + 3) / 2 = 4%. With 19 returns
    /// (20 closes): n/a.
    #[test]
    fn var_and_cvar_from_daily_closes() {
        let ts = |h: i64| bot_core::Timestamp::from_millis(h * HOUR);
        let mut curve = Vec::new();
        let mut equity = Vec::new();
        for d in 0..41i64 {
            if d == 5 {
                curve.push(ts(d * 24 + 1));
                equity.push(Notional::new(dec!(50)));
            }
            curve.push(ts(d * 24 + 23));
            equity.push(Notional::new(match d {
                10 => dec!(95),
                20 => dec!(97),
                _ => dec!(100),
            }));
        }
        assert_eq!(tail_risk(&curve, &equity), Some((dec!(0.03), dec!(0.04))));
        let (c, e) = (&curve[..21], &equity[..21]); // days 0..=19: 20 closes
        assert_eq!(tail_risk(c, e), None);
    }

    /// Two years of 365.25 days (17,532 h), cash 1000, no fees:
    ///   c0 h0 close 100: 1000 (the peak, at its time)
    ///   buy 4 @ 100 at h1 → cash 600; c1 close 95: 980
    ///   c2 h4380 close 80: 920 (drawdown 80 / 1000 = 0.08)
    ///   sell 2 @ 80 at h8760 (realized −40) → 760; c3 close 80: 920
    ///   sell 2 @ 225 at h13140 (realized +250) → 1210; c4 close 225: 1210
    ///   c5 h17532 close 225: 1210.
    /// CAGR √1.21 − 1 = 0.1; Calmar 0.1 / 0.08 = 1.25. Under water from
    /// c0 until c4: 13,140 h = 547.5 days. Profit factor 250 / 40 = 6.25,
    /// expectancy 210 / 2 = 105. Turnover (400 + 160 + 450) / mean equity
    /// (6240 / 6 = 1040) / 2 years = 101/208 = 0.485576923077 (12 dp).
    #[test]
    fn growth_drawdown_length_and_trade_stats() {
        let id = btcusdt().id.clone();
        let candles = vec![
            candle(&id, 0, ["100", "100", "100", "100"]),
            candle(&id, 1, ["100", "100", "95", "95"]),
            candle(&id, 4380, ["80", "80", "80", "80"]),
            candle(&id, 8760, ["80", "80", "80", "80"]),
            candle(&id, 13140, ["225", "225", "225", "225"]),
            candle(&id, 17532, ["225", "225", "225", "225"]),
        ];
        let run = RunReport {
            fills: vec![
                fill(Side::Buy, dec!(4), dec!(100), dec!(0), HOUR),
                fill(Side::Sell, dec!(2), dec!(80), dec!(0), 8760 * HOUR),
                fill(Side::Sell, dec!(2), dec!(225), dec!(0), 13140 * HOUR),
            ],
            ..RunReport::default()
        };
        let r = Report::compute(&run, &candles, &[btcusdt()], Notional::new(dec!(1000)));
        assert_eq!(r.final_equity, Notional::new(dec!(1210)));
        assert_eq!(r.max_drawdown, dec!(0.08));
        assert_eq!(r.cagr.unwrap().round_dp(12), dec!(0.1));
        assert_eq!(r.calmar.unwrap().round_dp(12), dec!(1.25));
        assert_eq!(r.longest_drawdown_days, dec!(547.5));
        assert_eq!(r.profit_factor, Some(dec!(6.25)));
        assert_eq!(r.expectancy, Some(Notional::new(dec!(105))));
        assert_eq!(r.turnover.unwrap().round_dp(12), dec!(0.485576923077));
        let text = r.to_string();
        for line in [
            "CAGR             10.00%",
            "calmar           1.25",
            "longest drawdown 547.5 days",
            "profit factor    6.25",
            "expectancy       105",
            "turnover (ann.)  0.49x",
        ] {
            assert!(text.contains(line), "{line} not in\n{text}");
        }
    }

    /// Peak 100 at day 0, 90 at day 1, back to 100 at day 2 (2 days),
    /// then 99 from day 5 to the end at day 9, never regained: 9 − 2 = 7
    /// days, the longer one. Cash 0 the whole time → CAGR none; equity
    /// gone at the end → −100%.
    #[test]
    fn longest_drawdown_counts_to_the_end_when_never_regained() {
        let t = |d: i64| Timestamp::from_millis(d * DAY_MS);
        let n = |e: Decimal| Notional::new(e);
        let curve = [t(0), t(1), t(2), t(5), t(9)];
        let equity = [
            n(dec!(100)),
            n(dec!(90)),
            n(dec!(100)),
            n(dec!(99)),
            n(dec!(99)),
        ];
        assert_eq!(
            longest_drawdown_days(n(dec!(100)), &curve, &equity),
            dec!(7)
        );
        assert_eq!(longest_drawdown_days(n(dec!(100)), &[], &[]), dec!(0));
        let long = [t(0), t(MIN_CAGR_DAYS)];
        assert_eq!(cagr(&long, &[n(dec!(100)), n(dec!(0))]), Some(dec!(-1)));
        assert_eq!(cagr(&long, &[n(dec!(0)), n(dec!(5))]), None);
        assert_eq!(
            cagr(&[t(0), t(MIN_CAGR_DAYS - 1)], &[n(dec!(1)), n(dec!(2))]),
            None
        );
    }

    /// Cash 1000, no trades, 10% in Earn at an assumed 8.76% APR: each
    /// hour earns 1000 · 0.1 · 0.0876 / 8760 = 0.001. Three closes an hour
    /// apart: two hours, 0.002, in final equity and the equity curve.
    /// Cash 1000 over closes at hours 1, 2, 3 (−1 ms), 10% in earn at
    /// 8.76% (1000·0.1·0.0876/8760 = 0.001 an hour: 0.002). The bill rate
    /// starts between the first two closes (ms 7,000,000, 17.52%): the
    /// first hour has no rate in force at its start, so cash earns
    /// nothing; the second earns half the rate on the 900 outside earn:
    /// 900·0.1752·0.5/8760 = 0.009. Equity 1000.011; the report says so.
    #[test]
    fn idle_cash_earns_the_rate_in_force_at_each_step_start() {
        let id = btcusdt().id.clone();
        let candles: Vec<Candle> = (0..3)
            .map(|i| candle(&id, i, ["100", "100", "100", "100"]))
            .collect();
        let cash = CashInterest {
            rate: RiskFree {
                name: "tbill_3m".into(),
                daily: vec![(bot_core::Timestamp::from_millis(7_000_000), dec!(17.52))],
            },
            share: dec!(0.5),
        };
        let r = Report::compute_with_cash(
            &RunReport::default(),
            &candles,
            &[],
            &[btcusdt()],
            Notional::new(dec!(1000)),
            Some(EarnModel {
                ratio: dec!(0.1),
                apr: dec!(0.0876),
            }),
            DividendTerms::GROSS,
            Some(&cash),
        );
        assert_eq!(r.earn_interest, Notional::new(dec!(0.002)));
        assert_eq!(r.cash_interest, Notional::new(dec!(0.009)));
        assert_eq!(r.final_equity, Notional::new(dec!(1000.011)));
        assert_eq!(r.cash_rate.as_deref(), Some("tbill_3m × 0.5"));
        assert!(
            r.to_string()
                .contains("cash interest    0.00900000 (idle cash at tbill_3m × 0.5")
        );
        let none = Report::compute(
            &RunReport::default(),
            &candles,
            &[btcusdt()],
            Notional::new(dec!(1000)),
        );
        assert_eq!(
            (none.cash_interest, none.cash_rate.as_deref()),
            (Notional::ZERO, None)
        );
        assert!(!none.to_string().contains("cash interest"));
    }

    #[test]
    fn earn_interest_accrues_on_the_cash_share() {
        let id = btcusdt().id.clone();
        let candles: Vec<Candle> = (0..3)
            .map(|i| candle(&id, i, ["100", "100", "100", "100"]))
            .collect();
        let earn = EarnModel {
            ratio: dec!(0.1),
            apr: dec!(0.0876),
        };
        let r = Report::compute_with_earn(
            &RunReport::default(),
            &candles,
            &[btcusdt()],
            Notional::new(dec!(1000)),
            Some(earn),
        );
        assert_eq!(r.earn_interest, Notional::new(dec!(0.002)));
        assert_eq!(r.final_equity, Notional::new(dec!(1000.002)));
        // Closes at hours 1, 2, 3 (−1 ms): 1000, then 0.001 more each hour.
        let curve: Vec<(i64, Decimal)> = r
            .equity_curve
            .iter()
            .map(|(t, e)| (t.as_millis(), e.get()))
            .collect();
        assert_eq!(
            curve,
            vec![
                (3_599_999, dec!(1000)),
                (7_199_999, dec!(1000.001)),
                (10_799_999, dec!(1000.002)),
            ]
        );
        assert!(r.to_string().contains("assumed APR of 8.76%"));
        let plain = Report::compute(
            &RunReport::default(),
            &candles,
            &[btcusdt()],
            Notional::new(dec!(1000)),
        );
        assert_eq!(plain.final_equity, Notional::new(dec!(1000)));
        assert!(!plain.to_string().contains("earn"));
    }

    /// Perpetual short, wallet 10,000: sell 1 @ 30,000 (fee 15) at t1's
    /// open; funding 0.01% at mark 29,500 stamped 15 ms after t3's open,
    /// later on the clock than t3's buy back @ 29,000 (fee 14.5, stamped at
    /// the open) but settled before it, as the broker does (t3's fills
    /// come with t3's close): the short receives 2.95. Cash: 9,985 → 9,987.95 → +1,000 − 14.5 = 10,973.45.
    /// Equity per close: t0 10,000; t1 (31,000) 9,985 − 1,000 = 8,985;
    /// t2 (29,000) 9,985 + 1,000 = 10,985; t3 10,973.45 → max drawdown
    /// 1,015 / 10,000. Realized −15 + 2.95 + 985.5 = 973.45; one closed
    /// trade, a win. Funding after the buy would pay nothing (10,970.5).
    #[test]
    fn perpetuals_count_pnl_not_notional_and_book_funding_first() {
        let perp = Instrument::new(bot_core::InstrumentSpec {
            class: AssetClass::Perpetual,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let id = perp.id.clone();
        let candles = vec![
            candle(&id, 0, ["30000", "30000", "30000", "30000"]),
            candle(&id, 1, ["30000", "31000", "30000", "31000"]),
            candle(&id, 2, ["31000", "31000", "29000", "29000"]),
            candle(&id, 3, ["29000", "29000", "29000", "29000"]),
        ];
        let run = RunReport {
            fills: vec![
                fill(Side::Sell, dec!(1), dec!(30000), dec!(15), HOUR),
                fill(Side::Buy, dec!(1), dec!(29000), dec!(14.5), 3 * HOUR),
            ],
            ..Default::default()
        };
        let events = vec![MarketEvent::Funding {
            instrument: id.clone(),
            rate: dec!(0.0001),
            mark: Price::new(dec!(29500)),
            ts: Timestamp::from_millis(3 * HOUR + 15),
        }];
        let r = Report::compute_full(
            &run,
            &candles,
            &events,
            &[perp],
            Notional::new(dec!(10000)),
            None,
        );
        assert_eq!(r.final_equity, Notional::new(dec!(10973.45)));
        assert_eq!(r.realized_pnl, Notional::new(dec!(973.45)));
        assert_eq!(r.funding, Notional::new(dec!(2.95)));
        assert_eq!(r.min_cash, Notional::new(dec!(9985)));
        assert_eq!(r.max_drawdown, dec!(0.1015));
        assert_eq!((r.closed_trades, r.win_rate), (1, Some(Decimal::ONE)));
    }

    /// A CFD short pays a dividend, a spot long receives it net. Short 1
    /// @ 30,000 (fee 15) at t1's open, wallet 10,000; a 100 dividend cut
    /// at t2's open + 1 ms (booked before t2's fills, as the broker sees
    /// it); bought back @ 29,000 (fee 14.5) at t3. Cash 9,985 → 9,885 →
    /// +1,000 − 14.5 = 10,870.5 = final equity; realized −15 − 100 + 1,000
    /// − 14.5 = 870.5; dividends −100. Spot, 40,000 cash, 30% withheld:
    /// buy 1 @ 30,000 (fee 15) → 9,985, receives 70 → 10,055; marked at
    /// 29,000: 39,055; realized 70.
    #[test]
    fn dividends_are_booked_like_funding() {
        let cfd = Instrument::new(bot_core::InstrumentSpec {
            class: AssetClass::Cfd,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let id = cfd.id.clone();
        let candles = vec![
            candle(&id, 0, ["30000", "30000", "30000", "30000"]),
            candle(&id, 1, ["30000", "31000", "30000", "31000"]),
            candle(&id, 2, ["31000", "31000", "29000", "29000"]),
            candle(&id, 3, ["29000", "29000", "29000", "29000"]),
        ];
        let events = vec![MarketEvent::CorporateAction(
            bot_core::CorpAction::Dividend(
                bot_core::Dividend::new(bot_core::DividendSpec {
                    instrument: id.clone(),
                    per_unit: dec!(100),
                    at: Timestamp::from_millis(2 * HOUR + 1),
                })
                .unwrap(),
            ),
        )];
        let short = RunReport {
            fills: vec![
                fill(Side::Sell, dec!(1), dec!(30000), dec!(15), HOUR),
                fill(Side::Buy, dec!(1), dec!(29000), dec!(14.5), 3 * HOUR),
            ],
            ..Default::default()
        };
        let r = Report::compute_full(
            &short,
            &candles,
            &events,
            &[cfd],
            Notional::new(dec!(10000)),
            None,
        );
        assert_eq!(r.final_equity, Notional::new(dec!(10870.5)));
        assert_eq!(r.realized_pnl, Notional::new(dec!(870.5)));
        assert_eq!(r.dividends, Notional::new(dec!(-100)));
        assert!(r.to_string().contains("dividends        -100"), "{r}");

        let long = RunReport {
            fills: vec![fill(Side::Buy, dec!(1), dec!(30000), dec!(15), HOUR)],
            ..Default::default()
        };
        let r = Report::compute_with_dividends(
            &long,
            &candles,
            &events,
            &[btcusdt()],
            Notional::new(dec!(40000)),
            None,
            DividendTerms::new(dec!(0.7), dec!(1)).unwrap(),
        );
        assert_eq!(r.final_equity, Notional::new(dec!(39055)));
        assert_eq!(r.realized_pnl, Notional::new(dec!(70)));
        assert_eq!(r.dividends, Notional::new(dec!(70)));
    }
}
