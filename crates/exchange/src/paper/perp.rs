//! Simulated execution for margined instruments: linear perpetuals
//! (Binance USDⓈ-M, one-way mode) and CFDs (eToro): [`PerpPaperBroker`].
//!
//! **CFDs** use the same broker with [`PerpTerms::cfd`]: isolated margin
//! per position, no funding, and instead of bracket liquidation a
//! close-out where the loss reaches half the position's margin (eToro's
//! terms, [`bot_core::margin::close_out_price`]), checked on the trade
//! bar. It fills like a stop at market: at the close-out price, or at the
//! bar's open when the price gapped past it; ordinary taker fee, no
//! clearance; the whole loss is the trader's (a gap can take more than
//! the margin), the wallet flooring at zero (negative balance protection).
//! A 1x long is never closed out: eToro buys the real share for it (no
//! 1x CFD long), as the live broker does; only the fee model differs
//! (eToro charges the share $1 an order).
//!
//! Orders fill exactly as in [`super::PaperBroker`] (same [`FillModel`],
//! [`SlippageModel`] and [`FeeModel`]; fees are paid in the quote), but
//! nothing is bought outright: a fill opens, adds to, reduces or flips a
//! signed [`Position`] (`Position::apply` for perpetuals), and margin moves
//! instead of cash:
//!
//! - **Isolated** (per symbol): opening `Δ` units moves `Δ × price /
//!   leverage` from the wallet into the position's own margin; closing a
//!   share of the position returns that share of its margin. Realized P&L
//!   and fees settle to the wallet. Funding is paid from (or to) the
//!   position's margin. At most that margin can be lost.
//! - **Cross**: positions share the wallet. Available = wallet + unrealized
//!   P&L of cross positions − their initial margin.
//!
//! **Margin adjustment** (`Broker::adjust_margin`, Binance
//! `positionMargin`): an isolated perpetual's margin can be topped up from
//! the wallet or partly taken back (margin plus unrealized P&L kept at
//! least the initial margin at the mark, as measured on Binance's demo);
//! the liquidation price moves with it.
//! A larger margin defers liquidation by risking more of the wallet.
//!
//! An order is refused (`Rejected`) when the leverage is above what the
//! symbol's bracket allows at the resulting size, or the margin to open it
//! (plus the taker fee) isn't available. Selling from flat opens a short.
//! Available counts what pending market orders that only reduce, sent
//! before it, are expected to free (at submit and again at the fill): live
//! the venue fills a market close at once, so an opening sent right after
//! it in a rotation finds that margin free.
//!
//! **Liquidation.** After each candle's fills, every position on the
//! instrument is checked against its liquidation price
//! ([`bot_core::margin::liquidation_price`]) at the bar's worst price for
//! it (a long's low, a short's high): the mark-price bar of the same open
//! time (`MarketEvent::Mark`, as the venue liquidates on mark) when one
//! was delivered, else the trade bar (the cautious stand-in). A breached
//! position is closed at its liquidation price (rounded to tick against
//! the trader) with a clearance fee of `clearance` × notional (an
//! assumption the caller states: Binance's varies by symbol), taken from
//! the margin left at that price and capped by it (isolated: the
//! position's margin; cross: the wallet), so nothing is lost past it.
//! Should a loss still exceed it, isolated loses its margin only and the
//! cross wallet floors at zero (the venue's insurance fund). The fill
//! carries order id
//! `liq-N`.

use super::account::{self, MarginAccount, PaperAccount, SavedTerms};
use super::broker::cap_at_limit;
use super::{Decision, FeeModel, FillModel, OrderState, SlippageModel};
use crate::{Broker, ExchangeError, Forgiven};
use async_trait::async_trait;
use bot_core::margin::{self, Brackets, MarginMode};
use bot_core::{
    AssetClass, Candle, CorpAction, Decimal, DividendTerms, Fee, Fill, FillSpec, Instrument,
    InstrumentId, Liquidity, MarketEvent, Notional, Order, OrderId, Position, Price, Qty, Side,
    Size,
};
use std::collections::HashMap;

/// A symbol's margin settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerpTerms {
    /// Leverage used to size margin (≥ 1).
    pub leverage: u32,
    pub mode: MarginMode,
    pub brackets: Brackets,
    /// `None`: liquidation by the brackets (Binance). `Some(ratio)`: a CFD's
    /// close-out (eToro): the position closes where its loss reaches
    /// `ratio` of its margin ([`margin::close_out_price`]); see the module
    /// docs.
    pub close_out: Option<Decimal>,
}

impl PerpTerms {
    /// Terms for an eToro CFD at `leverage`: isolated, closed out at
    /// [`margin::CFD_CLOSE_OUT`] of the margin, no maintenance brackets
    /// (one tier, rate 0, allowing up to `leverage`: the allowed leverages
    /// are the venue's eligibility list, checked by the caller).
    pub fn cfd(leverage: u32) -> Result<Self, ExchangeError> {
        let brackets = Brackets::new(vec![margin::Bracket {
            floor: Notional::ZERO,
            cap: Notional::new(Decimal::from(1_000_000_000_000_i64)),
            max_leverage: leverage.max(1),
            rate: Decimal::ZERO,
            cum: Decimal::ZERO,
        }])
        .map_err(|_| ExchangeError::Rejected("bad CFD terms"))?;
        Ok(Self {
            leverage,
            mode: MarginMode::Isolated,
            brackets,
            close_out: Some(margin::CFD_CLOSE_OUT),
        })
    }
}

struct Pending {
    order: Order,
    state: OrderState,
    /// Margin plus fee held for it until it fills or is cancelled.
    reserved: Notional,
    /// What a market order that only reduces is expected to free (margin
    /// back, P&L and fee at the reference price): orders submitted after
    /// it may count on it, as live, where the venue fills the market close
    /// before the next order arrives (a rotation: close one, open another
    /// in the same decision). Zero for anything else.
    frees: Notional,
}

/// See the module docs.
pub struct PerpPaperBroker {
    instruments: HashMap<InstrumentId, Instrument>,
    terms: HashMap<InstrumentId, PerpTerms>,
    fill_model: Box<dyn FillModel>,
    slippage: Box<dyn SlippageModel>,
    fees: Box<dyn FeeModel>,
    clearance: Decimal,
    wallet: Notional,
    /// The wallet it started with.
    initial: Notional,
    /// Net transfers in (positive) and out since.
    transferred: Notional,
    /// Losses the venue took over at forced closes (isolated shortfall,
    /// insurance, negative balance protection), in total.
    absorbed: Notional,
    isolated: HashMap<InstrumentId, Notional>,
    positions: HashMap<InstrumentId, Position>,
    pending: Vec<Pending>,
    marks: HashMap<InstrumentId, Price>,
    /// The latest mark-price bar per instrument (`MarketEvent::Mark`).
    mark_bars: HashMap<InstrumentId, Candle>,
    next_liq: u64,
    /// Share of a stock CFD's dividend booked ([`DividendTerms`]).
    dividends: DividendTerms,
    /// Losses absorbed at forced closes ([`Broker::forgiven`]).
    forgiven: Vec<Forgiven>,
    /// Scheduled delistings: from `at` the venue cancels the symbol's
    /// orders and refuses new ones (as the spot paper broker).
    delisting: HashMap<InstrumentId, bot_core::Timestamp>,
    /// Symbols the venue reports halted: new orders refused.
    halted: std::collections::HashSet<InstrumentId>,
    /// Time of the latest event.
    now: Option<bot_core::Timestamp>,
}

impl PerpPaperBroker {
    /// A broker for `instruments` (all perpetuals, each with `terms`),
    /// starting with `wallet` in the quote. `clearance` is the liquidation
    /// clearance fee rate assumed (`0.0125`).
    pub fn new(
        instruments: Vec<Instrument>,
        terms: HashMap<InstrumentId, PerpTerms>,
        fill_model: Box<dyn FillModel>,
        slippage: Box<dyn SlippageModel>,
        fees: Box<dyn FeeModel>,
        wallet: Notional,
        clearance: Decimal,
    ) -> Result<Self, ExchangeError> {
        for i in &instruments {
            if !i.is_margined() {
                return Err(ExchangeError::Rejected("not a perpetual or CFD"));
            }
            let t = terms
                .get(&i.id)
                .ok_or(ExchangeError::Rejected("perpetual without margin terms"))?;
            // A CFD is closed out per position (eToro), never by brackets;
            // its margin is its own.
            if i.class == AssetClass::Cfd
                && (t.close_out.is_none() || t.mode != MarginMode::Isolated)
            {
                return Err(ExchangeError::Rejected(
                    "a CFD needs isolated terms with a close-out",
                ));
            }
            if t.leverage == 0 || t.leverage > t.brackets.max_leverage(Notional::ZERO) {
                return Err(ExchangeError::Rejected("leverage outside the brackets"));
            }
        }
        if clearance < Decimal::ZERO || clearance >= Decimal::ONE || wallet.is_negative() {
            return Err(ExchangeError::Rejected("bad wallet or clearance fee"));
        }
        Ok(Self {
            instruments: instruments.into_iter().map(|i| (i.id.clone(), i)).collect(),
            terms,
            fill_model,
            slippage,
            fees,
            clearance,
            wallet,
            initial: wallet,
            transferred: Notional::ZERO,
            absorbed: Notional::ZERO,
            isolated: HashMap::new(),
            positions: HashMap::new(),
            pending: Vec::new(),
            marks: HashMap::new(),
            mark_bars: HashMap::new(),
            next_liq: 1,
            forgiven: Vec::new(),
            delisting: HashMap::new(),
            halted: std::collections::HashSet::new(),
            now: None,
            dividends: DividendTerms::GROSS,
        })
    }

    /// Books stock CFD dividends with `terms` (default gross): at a
    /// dividend's cut a long receives `long_paid` of it, a short pays
    /// `short_charged`, to and from the wallet (eToro: "cash available"),
    /// into realized P&L.
    pub fn with_dividend_terms(mut self, terms: DividendTerms) -> Self {
        self.dividends = terms;
        self
    }

    /// Quote not held as isolated margin, realized P&L and fees included.
    pub fn wallet(&self) -> Notional {
        self.wallet
    }

    /// Takes `amount` (> 0) out of the wallet (a transfer to another
    /// wallet): at most what no margin needs, i.e. the available balance
    /// with unrealized profit left out (Binance lets no unrealized profit
    /// leave the futures wallet). Isolated margins aren't in the wallet,
    /// so they're never touched.
    pub fn withdraw(&mut self, amount: Notional) -> Result<(), ExchangeError> {
        if !amount.is_positive() {
            return Err(ExchangeError::Rejected("transfer amount must be positive"));
        }
        let (_, _, upnl) = self.cross_others(None);
        let profit = if upnl.is_positive() {
            upnl
        } else {
            Notional::ZERO
        };
        if amount > self.available() - profit {
            return Err(ExchangeError::Rejected(
                "transfer exceeds what the futures wallet can spare",
            ));
        }
        self.wallet -= amount;
        self.transferred -= amount;
        Ok(())
    }

    /// Adds `amount` (> 0) to the wallet (a transfer in): cross positions
    /// and new orders can use it; an isolated position only through
    /// [`Broker::adjust_margin`].
    pub fn deposit(&mut self, amount: Notional) -> Result<(), ExchangeError> {
        if !amount.is_positive() {
            return Err(ExchangeError::Rejected("transfer amount must be positive"));
        }
        self.wallet += amount;
        self.transferred += amount;
        Ok(())
    }

    /// Margin held by an isolated position.
    pub fn isolated_margin(&self, id: &InstrumentId) -> Notional {
        self.isolated.get(id).copied().unwrap_or(Notional::ZERO)
    }

    /// The durable state ([`PaperAccount`]): wallet, isolated margins,
    /// positions, marks, terms. Working orders are not part of it: a
    /// restart starts with none.
    pub fn account(&self) -> MarginAccount {
        MarginAccount {
            initial: self.initial,
            transferred: self.transferred,
            absorbed: self.absorbed,
            wallet: self.wallet,
            isolated: self
                .isolated
                .iter()
                .filter(|(_, m)| !m.is_zero())
                .map(|(id, m)| (id.clone(), *m))
                .collect(),
            positions: account::sorted(self.positions.values().cloned().collect()),
            marks: self.marks.iter().map(|(id, p)| (id.clone(), *p)).collect(),
            terms: self
                .terms
                .iter()
                .map(|(id, t)| {
                    (
                        id.clone(),
                        SavedTerms {
                            leverage: t.leverage,
                            mode: t.mode,
                        },
                    )
                })
                .collect(),
            next_liq: self.next_liq,
        }
    }

    /// Restores `saved` into this broker, fresh from its constructor (no
    /// position, no order). Refused when the starting wallet differs (the
    /// books' wallet would no longer mean what the config says), an open
    /// position is outside the universe or was opened under other
    /// leverage or margin mode than its terms now say (its margin was
    /// sized under those: close it first, or set them back), isolated
    /// margin sits where no isolated position is open, or the money
    /// doesn't add up (`wallet + Σ isolated = initial + transferred +
    /// absorbed + Σ realized`, within [`super::TOLERANCE`]). Terms of a
    /// flat symbol may change freely.
    pub fn restore_account(&mut self, saved: MarginAccount) -> Result<(), ExchangeError> {
        let refuse = |m: String| Err(ExchangeError::PaperBooks(m));
        if !self.positions.is_empty() || !self.pending.is_empty() {
            return refuse("an account is restored only into a fresh broker".into());
        }
        if saved.initial != self.initial {
            return refuse(
                "[paper] initial_cash differs from the one these books started with: set \
                 it back, or start new books (another db / name)"
                    .into(),
            );
        }
        for p in &saved.positions {
            let id = p.instrument();
            if p.is_flat() {
                continue;
            }
            let (Some(inst), Some(now)) = (self.instruments.get(id), self.terms.get(id)) else {
                return refuse(format!(
                    "these books hold a position on {id}, which is not in the whitelist: add \
                     it back (close it), or start new books"
                ));
            };
            p.check_against(inst)
                .map_err(|e| ExchangeError::PaperBooks(format!("{id}: {e}")))?;
            let was = saved.terms.get(id);
            if was
                != Some(&SavedTerms {
                    leverage: now.leverage,
                    mode: now.mode,
                })
            {
                return refuse(format!(
                    "{id}: the open position was opened under other leverage or margin \
                     mode than [perp] now sets: set them back until it is closed"
                ));
            }
        }
        for (id, m) in &saved.isolated {
            let open = saved
                .positions
                .iter()
                .any(|p| p.instrument() == id && !p.is_flat());
            let isolated = saved
                .terms
                .get(id)
                .is_some_and(|t| t.mode == MarginMode::Isolated);
            if !m.is_zero() && !(open && isolated) {
                return refuse(format!(
                    "{id}: isolated margin saved without an open isolated position"
                ));
            }
        }
        saved.check_money().map_err(ExchangeError::PaperBooks)?;
        self.wallet = saved.wallet;
        self.transferred = saved.transferred;
        self.absorbed = saved.absorbed;
        self.isolated = saved.isolated.into_iter().collect();
        self.positions = saved
            .positions
            .into_iter()
            .map(|p| (p.instrument().clone(), p))
            .collect();
        self.marks = saved
            .marks
            .into_iter()
            .filter(|(id, _)| self.instruments.contains_key(id))
            .collect();
        self.next_liq = saved.next_liq.max(1);
        Ok(())
    }

    fn pos(&self, id: &InstrumentId) -> Position {
        self.positions
            .get(id)
            .cloned()
            .unwrap_or_else(|| Position::flat(id.clone()))
    }

    fn upnl(&self, id: &InstrumentId) -> Notional {
        match self.marks.get(id) {
            Some(m) => margin::unrealized_pnl(&self.pos(id), *m),
            None => Notional::ZERO,
        }
    }

    fn mode(&self, id: &InstrumentId) -> MarginMode {
        self.terms.get(id).map_or(MarginMode::Isolated, |t| t.mode)
    }

    /// Initial margin and unrealized P&L of cross positions, `except` one.
    fn cross_others(&self, except: Option<&InstrumentId>) -> (Notional, Notional, Notional) {
        let mut im = Notional::ZERO;
        let mut mm = Notional::ZERO;
        let mut upnl = Notional::ZERO;
        for (id, p) in &self.positions {
            if Some(id) == except || p.is_flat() || self.mode(id) != MarginMode::Cross {
                continue;
            }
            let t = &self.terms[id];
            im += margin::initial_margin(p.cost_basis(), t.leverage);
            let mark = self.marks.get(id).copied().unwrap_or_default();
            mm += t
                .brackets
                .maintenance(Notional::new(p.qty().get() * mark.get()));
            upnl += self.upnl(id);
        }
        (im, mm, upnl)
    }

    /// What a new order may still use, either mode (Binance's available
    /// balance): wallet + cross unrealized P&L − cross initial margin, less
    /// what pending orders hold. An isolated symbol can't take what the
    /// cross positions beside it need (none: the wallet).
    /// [`available`](Self::available) plus what the first `earlier`
    /// pending orders (submission order) will free: the market closes
    /// sent before the order being checked.
    fn available_after(&self, earlier: usize) -> Notional {
        self.available()
            + self.pending[..earlier.min(self.pending.len())]
                .iter()
                .map(|p| p.frees)
                .sum::<Notional>()
    }

    fn available(&self) -> Notional {
        let held: Notional = self.pending.iter().map(|p| p.reserved).sum();
        let (im, _, upnl) = self.cross_others(None);
        self.wallet + upnl - im - held
    }

    /// Where `id` is liquidated now; `None` flat or never.
    pub fn liquidation_price(&self, id: &InstrumentId) -> Option<Price> {
        let p = self.pos(id);
        let t = self.terms.get(id)?;
        if let Some(ratio) = t.close_out {
            // eToro has no 1x CFD long: the order buys the real share,
            // which is never closed out (the live broker does the same).
            if t.leverage == 1 && p.qty().get().is_sign_positive() {
                return None;
            }
            return margin::close_out_price(&p, t.leverage, ratio);
        }
        match t.mode {
            MarginMode::Isolated => margin::liquidation_price(
                &p,
                self.isolated_margin(id),
                Notional::ZERO,
                Notional::ZERO,
                &t.brackets,
            ),
            MarginMode::Cross => {
                let (_, mm, upnl) = self.cross_others(Some(id));
                margin::liquidation_price(&p, self.wallet, mm, upnl, &t.brackets)
            }
        }
    }

    /// Whether `side` `qty` opens anything: grows the position, or
    /// crosses zero into the other side (even a smaller one). Only such an
    /// order is checked for margin; one that only reduces is never refused.
    fn opens(&self, id: &InstrumentId, side: Side, qty: Decimal) -> bool {
        let held = self.pos(id).qty().get();
        let after = match side {
            Side::Buy => held + qty,
            Side::Sell => held - qty,
        };
        after.abs() > held.abs()
            || (!after.is_zero()
                && !held.is_zero()
                && after.is_sign_negative() != held.is_sign_negative())
    }

    /// `price` worsened by taker slippage, for an estimate of `order`
    /// (filled at the next open: just after it was decided).
    fn slipped(&self, inst: &Instrument, order: &Order, price: Price) -> Price {
        self.slipped_as(inst, order.side, order, price)
    }

    /// [`slipped`](Self::slipped) for a `side` trade decided with `order`.
    fn slipped_as(&self, inst: &Instrument, side: Side, order: &Order, price: Price) -> Price {
        self.slippage.apply(
            inst,
            side,
            super::Execution {
                price,
                liquidity: Liquidity::Taker,
                at_open: true,
            },
            super::slippage::next_open(order),
        )
    }

    fn quote_fee(
        &self,
        inst: &Instrument,
        side: Side,
        qty: Qty,
        price: Price,
        l: Liquidity,
    ) -> Notional {
        match self.fees.fee(inst, side, qty, price, l) {
            Fee::Quote(f) | Fee::Other { value: Some(f), .. } => f,
            // A perpetual's fee is in the quote: value a base fee there.
            Fee::Base(b) => inst.notional(b, price),
            Fee::Other { value: None, .. } => Notional::ZERO,
        }
    }

    /// Books a fill: position, margin, wallet. `liquidation`: an isolated
    /// position's loss stops at its margin (the rest is the venue's).
    fn book(
        &mut self,
        fill: &Fill,
        inst: &Instrument,
        liquidation: bool,
    ) -> Result<(), ExchangeError> {
        let id = fill.instrument.clone();
        let (after, iso, wallet_delta, absorbed) = self.flow(fill, inst, liquidation)?;
        self.wallet += wallet_delta;
        self.absorbed += absorbed;
        if self.mode(&id) == MarginMode::Isolated {
            self.isolated.insert(id.clone(), iso);
        }
        self.positions.insert(id, after);
        Ok(())
    }

    /// What `fill` would do: the position after it, the isolated margin
    /// after it, the change to the wallet, and the loss the venue takes
    /// over. Isolated: the closed share of the margin (all of it on a flip
    /// or close) plus realized P&L and fee come back, margin for what
    /// opened (units × fill price / leverage) goes out; `liquidation`:
    /// what comes back is never below zero (the shortfall is the venue's).
    /// Cross: realized P&L and fee.
    fn flow(
        &self,
        fill: &Fill,
        inst: &Instrument,
        liquidation: bool,
    ) -> Result<(Position, Notional, Notional, Notional), ExchangeError> {
        let id = &fill.instrument;
        let before = self.pos(id);
        let mut after = before.clone();
        after
            .apply(fill, inst)
            .map_err(|_| ExchangeError::Rejected("fill does not fit the position"))?;
        let realized = after.realized_pnl() - before.realized_pnl();
        if self.mode(id) != MarginMode::Isolated {
            return Ok((after, Notional::ZERO, realized, Notional::ZERO));
        }
        let (old, new) = (before.qty().get().abs(), after.qty().get().abs());
        let flipped = !before.is_flat()
            && !after.is_flat()
            && before.qty().is_negative() != after.qty().is_negative();
        let iso = self.isolated_margin(id);
        let closed = if flipped {
            old
        } else {
            (old - new).max(Decimal::ZERO)
        };
        let release = if old.is_zero() {
            Notional::ZERO
        } else {
            iso * (closed / old)
        };
        let mut back = release + realized;
        let mut absorbed = Notional::ZERO;
        if liquidation && back.is_negative() {
            absorbed = -back;
            back = Notional::ZERO;
        }
        let opened = if flipped {
            new
        } else {
            (new - old).max(Decimal::ZERO)
        };
        let lev = Decimal::from(self.terms[id].leverage);
        let alloc = Notional::new(opened * fill.price.get() / lev);
        let iso = if after.is_flat() {
            Notional::ZERO
        } else {
            iso - release + alloc
        };
        Ok((after, iso, back - alloc, absorbed))
    }

    /// Free quote an order of `qty` at `price` (fee `fee`) would take if
    /// it filled: isolated, exactly what [`flow`](Self::flow) would take
    /// from the wallet (a flip gets the old margin and its P&L back first);
    /// cross, the change in initial margin less realized P&L and fee. Zero
    /// or less: it frees margin.
    fn need(
        &self,
        inst: &Instrument,
        side: Side,
        qty: Qty,
        price: Price,
        fee: Notional,
    ) -> Result<Notional, ExchangeError> {
        let probe = Fill::new(FillSpec {
            order_id: OrderId::new("margin-check")
                .map_err(|_| ExchangeError::Rejected("margin check"))?,
            instrument: inst.id.clone(),
            side,
            qty,
            price,
            fee: Fee::Quote(fee),
            liquidity: Liquidity::Taker,
            ts: bot_core::Timestamp::from_millis(0),
        })
        .map_err(|_| ExchangeError::Rejected("invalid order size or price"))?;
        let (after, _, wallet_delta, _) = self.flow(&probe, inst, false)?;
        if self.mode(&inst.id) == MarginMode::Isolated {
            return Ok(-wallet_delta);
        }
        let lev = self.terms[&inst.id].leverage;
        let im = |p: &Position| margin::initial_margin(p.cost_basis(), lev);
        Ok(im(&after) - im(&self.pos(&inst.id)) - wallet_delta)
    }

    /// [`need`](Self::need) of a market trade of `signed` units (buy > 0)
    /// at `reference`, slipped and charged the taker fee as one decided
    /// with `order`; zero for no units.
    fn need_signed(
        &self,
        inst: &Instrument,
        order: &Order,
        signed: Decimal,
        reference: Price,
    ) -> Result<Notional, ExchangeError> {
        if signed.is_zero() {
            return Ok(Notional::ZERO);
        }
        let side = if signed.is_sign_positive() {
            Side::Buy
        } else {
            Side::Sell
        };
        let qty = Qty::new(signed.abs());
        let price = self.slipped_as(inst, side, order, reference);
        let fee = self.quote_fee(inst, side, qty, price, Liquidity::Taker);
        self.need(inst, side, qty, price, fee)
    }

    /// The bar the venue liquidates on: the mark bar of `c`'s open time
    /// when delivered, else `c` itself (cautious stand-in).
    fn liquidation_range<'a>(&'a self, c: &'a Candle) -> &'a Candle {
        self.mark_bars
            .get(&c.instrument)
            .filter(|m| m.open_time == c.open_time)
            .unwrap_or(c)
    }

    /// Whether `c`'s position reaches its liquidation price during `c`.
    fn breached(&self, c: &Candle) -> bool {
        let p = self.pos(&c.instrument);
        if p.is_flat() {
            return false;
        }
        let Some(lp) = self.liquidation_price(&c.instrument) else {
            return false;
        };
        let range = self.liquidation_range(c);
        if p.qty().is_positive() {
            range.low <= lp
        } else {
            range.high >= lp
        }
    }

    /// Whether a fill on `c`'s instrument must wait for the liquidation:
    /// the bar breaches the liquidation price and the fill isn't at an
    /// open short of it. Order inside a bar is unknowable, so the worse
    /// case: liquidation first (a stop below a long's liquidation price
    /// would otherwise sell past the margin; a fill at the bar's open
    /// before the breach is real).
    fn liquidation_first(&self, c: &Candle, at_open: bool, price: Price) -> bool {
        if !self.breached(c) {
            return false;
        }
        if !at_open {
            return true;
        }
        let Some(lp) = self.liquidation_price(&c.instrument) else {
            return false;
        };
        if self.pos(&c.instrument).qty().is_positive() {
            price <= lp
        } else {
            price >= lp
        }
    }

    /// Liquidates a position breached at `c`; the liquidation fill. A
    /// Binance liquidation cancels the symbol's open orders (Binance's
    /// liquidation rules: open orders are cancelled first); an eToro CFD
    /// close-out leaves them (orders there aren't tied to positions).
    fn liquidate(&mut self, c: &Candle) -> Option<Fill> {
        let id = &c.instrument;
        if !self.breached(c) {
            return None;
        }
        let p = self.pos(id);
        let lp = self.liquidation_price(id)?;
        let long = p.qty().is_positive();
        let range = self.liquidation_range(c).clone();
        let inst = self.instruments.get(id)?.clone();
        let close_out = self.terms.get(id).is_some_and(|t| t.close_out.is_some());
        // A CFD's close-out is a stop executed at market: a bar that opens
        // past it fills at that open (worse), not at the trigger.
        let lp = match (close_out, long) {
            (true, true) if range.open < lp => range.open,
            (true, false) if range.open > lp => range.open,
            _ => lp,
        };
        // Closing a long sells: price rounded down; a short buys: up.
        // A price within a tick of Decimal's limit can't round outward:
        // kept raw (no venue quotes there; liquidating beats skipping it).
        let (side, price) = if long {
            (Side::Sell, inst.round_price(lp, Side::Buy).unwrap_or(lp))
        } else {
            (Side::Buy, inst.round_price(lp, Side::Sell).unwrap_or(lp))
        };
        let qty = Qty::new(p.qty().get().abs());
        if close_out {
            return self.close_out(c, &inst, side, qty, price);
        }
        self.pending.retain(|o| o.order.instrument != *id);
        // The clearance fee comes out of the margin left at that price
        // (Binance), never more: isolated = its margin, cross = the wallet.
        // Cross: the other cross positions' unrealized P&L is margin too
        // (the liquidation price counts it), so it backs this loss before
        // any insurance does.
        let entry = p.cost_basis().get() / p.qty().get();
        let pnl = p.qty().get() * (price.get() - entry);
        let others = self.cross_others(Some(id)).2;
        let left = match self.mode(id) {
            MarginMode::Isolated => self.isolated_margin(id).get(),
            MarginMode::Cross => self.wallet.get() + others.get(),
        } + pnl;
        let fee = Notional::new(
            (inst.notional(qty, price).get() * self.clearance)
                .min(left)
                .max(Decimal::ZERO),
        );
        let order_id = OrderId::new(format!("liq-{}", self.next_liq)).ok()?;
        self.next_liq += 1;
        let fill = Fill::new(FillSpec {
            order_id,
            instrument: id.clone(),
            side,
            qty,
            price,
            fee: Fee::Quote(fee),
            liquidity: Liquidity::Taker,
            ts: c.close_time,
        })
        .ok()?;
        tracing::warn!(instrument = %id, "paper perpetual liquidated");
        self.book(&fill, &inst, true).ok()?;
        // Cross: a loss past the account's equity (wallet + the other
        // cross positions' unrealized P&L) is the insurance fund's; a
        // loss those profits cover stays the trader's (the wallet may go
        // below zero while they are open).
        if self.mode(id) == MarginMode::Cross && self.wallet + others < Notional::ZERO {
            self.forgive(&fill, -others);
        }
        Some(fill)
    }
}

impl PerpPaperBroker {
    /// Raises the wallet to `floor` after the forced close `fill`, and
    /// records what the venue absorbed.
    fn forgive(&mut self, fill: &Fill, floor: Notional) {
        let amount = floor - self.wallet;
        if amount.is_positive() {
            self.wallet = floor;
            self.absorbed += amount;
            self.forgiven.push(Forgiven {
                at: fill.ts,
                instrument: fill.instrument.clone(),
                amount,
            });
        }
    }

    /// A CFD's forced close at `price`: the ordinary taker fee (eToro
    /// charges its usual spread, no clearance fee), and the loss is the
    /// trader's in full, past the position's margin on a gap (the terms:
    /// "you may lose more than your deposit in a trade"); the wallet
    /// floors at zero (retail negative balance protection).
    fn close_out(
        &mut self,
        c: &Candle,
        inst: &Instrument,
        side: Side,
        qty: Qty,
        price: Price,
    ) -> Option<Fill> {
        let fee = self.quote_fee(inst, side, qty, price, Liquidity::Taker);
        let order_id = OrderId::new(format!("liq-{}", self.next_liq)).ok()?;
        self.next_liq += 1;
        let fill = Fill::new(FillSpec {
            order_id,
            instrument: inst.id.clone(),
            side,
            qty,
            price,
            fee: Fee::Quote(fee),
            liquidity: Liquidity::Taker,
            ts: c.close_time,
        })
        .ok()?;
        tracing::warn!(instrument = %inst.id, "paper CFD closed out: loss reached its margin limit");
        self.book(&fill, inst, false).ok()?;
        // Negative balance protection is the account's: the other
        // positions' margin and unrealized P&L still back this loss.
        let others: Notional = self
            .positions
            .keys()
            .filter(|k| **k != inst.id)
            .map(|k| self.isolated_margin(k) + self.upnl(k))
            .sum();
        if self.wallet + others < Notional::ZERO {
            self.forgive(&fill, -others);
        }
        Some(fill)
    }
}

#[async_trait]
impl Broker for PerpPaperBroker {
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError> {
        let inst = self
            .instruments
            .get(&order.instrument)
            .ok_or_else(|| ExchangeError::UnknownInstrument(order.instrument.clone()))?
            .clone();
        if self.pending.iter().any(|p| p.order.id == order.id) {
            return Err(ExchangeError::DuplicateOrder(order.id.clone()));
        }
        crate::check_reduce_only(self.pos(&order.instrument).qty().get(), &order)?;
        if inst.class == AssetClass::Cfd {
            crate::check_cfd_order(self.pos(&order.instrument).qty().get(), &order)?;
        }
        // Same refusals as the spot paper broker and the venue: what the
        // fill model can't execute (eToro: stops, IOC/FOK) and orders past
        // the instrument's open-order caps.
        self.fill_model
            .accepts(&order)
            .map_err(ExchangeError::Rejected)?;
        crate::check_open_count(&inst, self.pending.iter().map(|p| &p.order), &order)?;
        if let (Some(at), Some(now)) = (self.delisting.get(&order.instrument), self.now)
            && now >= *at
        {
            return Err(ExchangeError::Rejected("instrument delisted"));
        }
        if self.halted.contains(&order.instrument) {
            return Err(ExchangeError::Rejected("instrument halted"));
        }
        let reference = self
            .marks
            .get(&order.instrument)
            .copied()
            .ok_or(ExchangeError::Rejected("no price yet to check the margin"))?;
        let signed_units = |o: &Order| {
            let q = match o.size {
                Size::Base(q) => q.get(),
                Size::Quote(n) => n.get() / self.slipped(&inst, o, reference).get(),
            };
            match o.side {
                Side::Buy => q,
                Side::Sell => -q,
            }
        };
        let signed = signed_units(&order);
        // Market orders sent earlier on this instrument fill first: this
        // one is judged on the position they leave, so two closes of one
        // position don't both free its margin, and a second "close" that
        // would open the other way needs margin.
        let ahead: Decimal = self
            .pending
            .iter()
            .filter(|p| {
                p.order.instrument == order.instrument
                    && matches!(p.order.kind, bot_core::OrderKind::Market)
            })
            .map(|p| signed_units(&p.order))
            .sum();
        let price = self.slipped(&inst, &order, reference);
        let t = &self.terms[&order.instrument];
        let before = self.pos(&order.instrument).qty().get() + ahead;
        // Reduce-only is clipped at the fill to what's left: never opens.
        let signed = if order.reduce_only()
            && (before + signed).is_sign_negative() != before.is_sign_negative()
        {
            -before
        } else {
            signed
        };
        let after_qty = before + signed;
        let after = Notional::new(after_qty.abs() * price.get());
        if t.leverage > t.brackets.max_leverage(after) {
            return Err(ExchangeError::Rejected(
                "leverage above the bracket's maximum for this size",
            ));
        }
        let opens = after_qty.abs() > before.abs()
            || (!after_qty.is_zero()
                && !before.is_zero()
                && after_qty.is_sign_negative() != before.is_sign_negative());
        // What this order adds to what the earlier ones already need.
        let need = self.need_signed(&inst, &order, ahead + signed, reference)?
            - self.need_signed(&inst, &order, ahead, reference)?;
        let reserved = need.max(Notional::ZERO);
        if opens && reserved > self.available_after(self.pending.len()) {
            return Err(ExchangeError::Rejected("insufficient margin"));
        }
        let frees = if !opens && matches!(order.kind, bot_core::OrderKind::Market) {
            (-need).max(Notional::ZERO)
        } else {
            Notional::ZERO
        };
        let id = order.id.clone();
        let state = OrderState::new(
            self.fill_model.as_ref(),
            &order,
            self.marks.get(&order.instrument).copied(),
        );
        self.pending.push(Pending {
            order,
            state,
            reserved,
            frees,
        });
        Ok(id)
    }

    async fn cancel(&mut self, id: OrderId) -> Result<(), ExchangeError> {
        let before = self.pending.len();
        self.pending.retain(|p| p.order.id != id);
        if self.pending.len() == before {
            return Err(ExchangeError::UnknownOrder(id));
        }
        Ok(())
    }

    async fn settle(&mut self, event: &MarketEvent) -> Result<Vec<Fill>, ExchangeError> {
        // Venue status first, as the spot paper broker: a delisting from
        // its time cancels the symbol's orders; a halt refuses new ones.
        match event {
            MarketEvent::Delisting { instrument, at, .. } => match at {
                Some(at) => {
                    self.delisting.insert(instrument.clone(), *at);
                }
                None => {
                    self.delisting.remove(instrument);
                }
            },
            MarketEvent::TradingStatus {
                instrument,
                trading,
                ..
            } => {
                if *trading {
                    self.halted.remove(instrument);
                } else {
                    self.halted.insert(instrument.clone());
                }
            }
            _ => {}
        }
        let now = event.ts();
        self.now = Some(now);
        let delisting = &self.delisting;
        self.pending.retain(|p| {
            let gone = delisting
                .get(&p.order.instrument)
                .is_some_and(|at| now >= *at);
            if gone {
                tracing::warn!(order = %p.order.id, instrument = %p.order.instrument, "instrument delisted; order cancelled");
            }
            !gone
        });
        match event {
            MarketEvent::Funding {
                instrument,
                rate,
                mark,
                ..
            } => {
                if let Some(p) = self.positions.get_mut(instrument) {
                    let paid = p.apply_funding(*rate, *mark);
                    if self.mode(instrument) == MarginMode::Isolated {
                        let iso = self.isolated_margin(instrument) + paid;
                        self.isolated.insert(instrument.clone(), iso);
                    } else {
                        self.wallet += paid;
                    }
                }
                self.marks.insert(instrument.clone(), *mark);
                Ok(Vec::new())
            }
            MarketEvent::Mark(m) => {
                self.mark_bars.insert(m.instrument.clone(), m.clone());
                Ok(Vec::new())
            }
            MarketEvent::CorporateAction(CorpAction::Dividend(d)) => {
                // eToro books a CFD's dividend to the cash available, on
                // the ex-date; the position's margin and units stay.
                if let Some(p) = self.positions.get_mut(&d.instrument) {
                    self.wallet += p.apply_dividend(d, &self.dividends);
                }
                Ok(Vec::new())
            }
            MarketEvent::CorporateAction(CorpAction::Split(split)) => {
                // A stock CFD's split: units × ratio, margin and basis
                // unchanged (the position's value didn't move); the last
                // mark moves to the new scale. The engine cancels working
                // orders on it next.
                if let Some(p) = self.positions.get_mut(&split.instrument) {
                    p.apply_split(split.ratio);
                }
                if let Some(m) = self.marks.get_mut(&split.instrument) {
                    *m = Price::new(m.get() / split.ratio);
                }
                self.mark_bars.remove(&split.instrument);
                Ok(Vec::new())
            }
            MarketEvent::Candle(c) => {
                let mut fills = Vec::new();
                let mut i = 0;
                while i < self.pending.len() {
                    let p = &self.pending[i];
                    if p.order.instrument != c.instrument || c.open_time <= p.order.created_at {
                        i += 1;
                        continue;
                    }
                    match self.fill_model.evaluate(&p.order, p.state, c) {
                        Decision::Fill(exec) => {
                            let p = self.pending.remove(i);
                            let inst = self.instruments[&p.order.instrument].clone();
                            let slipped =
                                self.slippage.apply(&inst, p.order.side, exec, exec.time(c));
                            // eToro's touched limit runs at market: its
                            // slippage isn't capped (`FillModel::caps_at_limit`).
                            let price = if self.fill_model.caps_at_limit() {
                                cap_at_limit(&p.order, slipped)
                            } else {
                                slipped
                            };
                            let qty = match p.order.size {
                                Size::Base(q) => q,
                                Size::Quote(n) => {
                                    let q = inst.round_qty(Qty::new(n.get() / price.get()));
                                    // Too small for the venue's filters at
                                    // the real price: dropped, as the spot
                                    // paper broker and the venue do.
                                    if inst.check_order(q, price).is_err() {
                                        tracing::warn!(order = %p.order.id, "paper perpetual fill dropped: quote budget too small");
                                        continue;
                                    }
                                    q
                                }
                            };
                            // Reduce-only never opens or flips: clipped to
                            // what is left against it (the venue's rule).
                            let qty = if p.order.reduce_only() {
                                let held = self.pos(&p.order.instrument).qty().get();
                                let room = match p.order.side {
                                    Side::Buy => -held,
                                    Side::Sell => held,
                                };
                                Qty::new(qty.get().min(room.max(Decimal::ZERO)))
                            } else {
                                qty
                            };
                            if !qty.is_positive() {
                                continue;
                            }
                            // Liquidation came first: this order is gone
                            // with it (cancelled by Binance; a CFD order
                            // past flat would be refused).
                            if self.liquidation_first(c, exec.at_open, price) {
                                fills.extend(self.liquidate(c));
                                continue;
                            }
                            let fee =
                                self.quote_fee(&inst, p.order.side, qty, price, exec.liquidity);
                            // Margin at the real fill price, against what is
                            // free now (its own reservation released): short
                            // → dropped unfilled, as the venue would refuse.
                            let opens = self.opens(&p.order.instrument, p.order.side, qty.get());
                            let need = self.need(&inst, p.order.side, qty, price, fee)?;
                            // `p` was at index `i`: those before it were
                            // sent first, so their closes count.
                            if opens && need > self.available_after(i) {
                                tracing::warn!(order = %p.order.id, "paper perpetual fill dropped: insufficient margin");
                                continue;
                            }
                            let fill = Fill::new(FillSpec {
                                order_id: p.order.id.clone(),
                                instrument: p.order.instrument.clone(),
                                side: p.order.side,
                                qty,
                                price,
                                fee: Fee::Quote(fee),
                                liquidity: exec.liquidity,
                                ts: if exec.at_open {
                                    c.open_time
                                } else {
                                    c.close_time
                                },
                            })
                            .map_err(|_| ExchangeError::Rejected("invalid paper fill"))?;
                            if let Err(e) = self.book(&fill, &inst, false) {
                                tracing::warn!(order = %p.order.id, error = %e, "paper perpetual fill dropped");
                                continue;
                            }
                            fills.push(fill);
                        }
                        Decision::Trigger => {
                            self.pending[i].state = OrderState {
                                triggered: true,
                                first_look: true,
                                marketable: false,
                            };
                            i += 1;
                        }
                        Decision::Rest => {
                            self.pending[i].state.first_look = false;
                            i += 1;
                        }
                        Decision::Expire => {
                            self.pending.remove(i);
                        }
                    }
                }
                fills.extend(self.liquidate(c));
                self.marks.insert(c.instrument.clone(), c.close);
                Ok(fills)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Isolated perpetuals only (a CFD's margin is fixed at entry: eToro
    /// offers no change; cross has no position margin). An addition comes
    /// from what is available (wallet less pending orders' reservations);
    /// a removal must leave margin + unrealized P&L ≥ |qty| × mark /
    /// leverage (the mark: last mark bar, else last close). Binance
    /// publishes no formula; measured on demo 2026-12-17 (ETHUSDT 20x,
    /// margin 6.38264, initial 1.39379, UPNL +0.0021): 4.99 let go, 5
    /// refused, so a profit counts (without it the most would be 4.98885).
    async fn adjust_margin(
        &mut self,
        instrument: &InstrumentId,
        delta: Notional,
    ) -> Result<(), ExchangeError> {
        let t = self
            .terms
            .get(instrument)
            .ok_or_else(|| ExchangeError::UnknownInstrument(instrument.clone()))?;
        if t.mode != MarginMode::Isolated || t.close_out.is_some() {
            return Err(ExchangeError::Rejected(
                "margin can be adjusted on an isolated perpetual only",
            ));
        }
        let leverage = t.leverage;
        let p = self.pos(instrument);
        if p.is_flat() {
            return Err(ExchangeError::Rejected("no position to adjust margin on"));
        }
        // As the live broker sends it (8 dp, toward zero).
        let delta = margin::transfer_amount(delta);
        if delta.is_zero() {
            return Err(ExchangeError::Rejected("margin change of zero"));
        }
        let iso = self.isolated_margin(instrument);
        if delta.is_positive() {
            if delta > self.available() {
                return Err(ExchangeError::Rejected(
                    "the wallet can't cover the added margin",
                ));
            }
        } else {
            let mark = *self.marks.get(instrument).ok_or(ExchangeError::Rejected(
                "no price yet to value the position",
            ))?;
            let upnl = margin::unrealized_pnl(&p, mark);
            let need = margin::initial_margin(Notional::new(p.qty().get() * mark.get()), leverage);
            if iso + delta + upnl < need {
                return Err(ExchangeError::Rejected(
                    "removing that much would leave less than the initial margin",
                ));
            }
            // A profit lets margin go, never more than the position holds:
            // unrealized profit isn't cash to withdraw.
            if (iso + delta).is_negative() {
                return Err(ExchangeError::Rejected(
                    "can't remove more margin than the position holds",
                ));
            }
        }
        self.wallet -= delta;
        self.isolated.insert(instrument.clone(), iso + delta);
        Ok(())
    }

    fn position(&self, instrument: &InstrumentId) -> Position {
        self.pos(instrument)
    }

    fn open_orders(&self) -> Vec<Order> {
        self.pending.iter().map(|p| p.order.clone()).collect()
    }

    fn forgiven(&self) -> Vec<Forgiven> {
        self.forgiven.clone()
    }

    /// The wallet plus every isolated margin (quote the account holds,
    /// unrealized P&L aside), and the available balance.
    fn quote_cash(&self, asset: &bot_core::Asset) -> Option<crate::QuoteCash> {
        if !self.instruments.values().any(|i| i.quote == *asset) {
            return None;
        }
        Some(crate::QuoteCash {
            held: self.wallet + self.isolated.values().copied().sum::<Notional>(),
            spendable: self.available().max(Notional::ZERO),
        })
    }

    fn paper_account(&self) -> Option<PaperAccount> {
        Some(PaperAccount::Margin(self.account()))
    }

    fn restore_paper_account(&mut self, account: PaperAccount) -> Result<(), ExchangeError> {
        match account {
            PaperAccount::Margin(a) => self.restore_account(a),
            PaperAccount::Spot(_) => Err(ExchangeError::PaperBooks(
                "these books are a spot account; this run trades on margin".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::test_support::candle;
    use crate::paper::{BpsSlippage, FeeAsset, NextOpenFillModel, RateFee};
    use bot_core::margin::Bracket;
    use bot_core::{InstrumentSpec, OrderKind, OrderSpec, Timestamp};
    use rust_decimal_macros::dec;

    fn perp() -> Instrument {
        let spot = crate::paper::test_support::btcusdt();
        Instrument::new(InstrumentSpec {
            class: AssetClass::Perpetual,
            tick_size: Price::new(dec!(0.1)),
            lot_size: Qty::new(dec!(0.001)),
            min_qty: Qty::new(dec!(0.001)),
            ..(*spot).clone()
        })
        .unwrap()
    }

    /// Two tiers: < 50,000 notional 50x / 0.4% / cum 0; above 20x / 1% /
    /// cum 300.
    fn brackets() -> Brackets {
        Brackets::new(vec![
            Bracket {
                floor: Notional::ZERO,
                cap: Notional::new(dec!(50000)),
                max_leverage: 50,
                rate: dec!(0.004),
                cum: dec!(0),
            },
            Bracket {
                floor: Notional::new(dec!(50000)),
                cap: Notional::new(dec!(100000000)),
                max_leverage: 20,
                rate: dec!(0.01),
                cum: dec!(300),
            },
        ])
        .unwrap()
    }

    /// Flat: the whole wallet held and available, in the perp's quote only.
    #[test]
    fn quote_cash_is_the_wallet() {
        let b = broker(dec!(1000), 2, MarginMode::Isolated);
        let thousand = Notional::new(dec!(1000));
        assert_eq!(
            b.quote_cash(&perp().quote),
            Some(crate::QuoteCash {
                held: thousand,
                spendable: thousand,
            })
        );
        assert_eq!(b.quote_cash(&perp().base), None);
    }

    /// Maker 0.02%, taker 0.05%, no slippage, clearance 1.25%.
    fn broker(wallet: Decimal, leverage: u32, mode: MarginMode) -> PerpPaperBroker {
        let p = perp();
        let terms = HashMap::from([(
            p.id.clone(),
            PerpTerms {
                leverage,
                mode,
                brackets: brackets(),
                close_out: None,
            },
        )]);
        PerpPaperBroker::new(
            vec![p],
            terms,
            Box::new(NextOpenFillModel),
            Box::new(BpsSlippage::new(dec!(0)).unwrap()),
            Box::new(RateFee::new(dec!(0.0002), dec!(0.0005), FeeAsset::Quote).unwrap()),
            Notional::new(wallet),
            dec!(0.0125),
        )
        .unwrap()
    }

    fn market(n: u32, side: Side, qty: Decimal, after: i64) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new(format!("o-{n}")).unwrap(),
            instrument: perp().id.clone(),
            side,
            size: Size::Base(Qty::new(qty)),
            kind: OrderKind::Market,
            created_at: candle(after, ["1", "1", "1", "1"]).close_time,
        })
        .unwrap()
    }

    async fn bar(b: &mut PerpPaperBroker, i: i64, ohlc: [&str; 4]) -> Vec<Fill> {
        b.settle(&MarketEvent::Candle(candle(i, ohlc)))
            .await
            .unwrap()
    }

    /// Isolated 10x, wallet 10,000. Buy 1 @ 30,000 (fee 15): 3,000 moves
    /// to the position, wallet 6,985. Sell 1 @ 31,000 (fee 15.5): +1,000,
    /// the 3,000 back → wallet 10,969.5 = 10,000 − 15 + 1,000 − 15.5.
    #[tokio::test]
    async fn isolated_round_trip_moves_margin_and_settles_pnl() {
        let mut b = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        b.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        let f = bar(&mut b, 1, ["30000", "31000", "29900", "31000"]).await;
        assert_eq!(f.len(), 1);
        assert_eq!(b.wallet(), Notional::new(dec!(6985)));
        assert_eq!(b.isolated_margin(&perp().id), Notional::new(dec!(3000)));
        b.submit(market(2, Side::Sell, dec!(1), 1)).await.unwrap();
        bar(&mut b, 2, ["31000", "31000", "31000", "31000"]).await;
        assert!(b.position(&perp().id).is_flat());
        assert_eq!(b.wallet(), Notional::new(dec!(10969.5)));
        assert_eq!(b.isolated_margin(&perp().id), Notional::ZERO);
    }

    /// Same long; LP = (3000 − 30000)/(0.004 − 1) = 27,108.43…, sold at
    /// 27,108.4 (tick, against the trader): loss 2,891.6 leaves 108.4 of
    /// margin; 1.25% clearance (338.855) is capped at it → fee 108.4, the
    /// margin is gone, nothing more: wallet stays 6,985. A bar whose low
    /// stays above LP doesn't liquidate.
    #[tokio::test]
    async fn isolated_long_is_liquidated_at_its_price_and_loses_only_its_margin() {
        let mut b = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        b.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut b, 1, ["30000", "30000", "27200", "28000"]).await;
        assert_eq!(
            b.liquidation_price(&perp().id).unwrap().get().round_dp(2),
            dec!(27108.43)
        );
        let f = bar(&mut b, 2, ["28000", "28000", "27000", "27500"]).await;
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].order_id.as_str(), "liq-1");
        assert_eq!(
            (f[0].side, f[0].price),
            (Side::Sell, Price::new(dec!(27108.4)))
        );
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(108.4))));
        assert_eq!(f[0].ts, candle(2, ["1", "1", "1", "1"]).close_time);
        assert!(b.position(&perp().id).is_flat());
        assert_eq!(b.wallet(), Notional::new(dec!(6985)));
    }

    /// At 1,000: a 4-quote market buy = 0.004 (a whole number of lots,
    /// ≥ min qty) but notional 4 < min notional 5: dropped, no fill. 40
    /// quote → 0.04 (notional 40) fills.
    #[tokio::test]
    async fn a_quote_budget_below_the_filters_is_dropped() {
        let quote = |n: u32, amount: Decimal| {
            Order::new(OrderSpec {
                id: OrderId::new(format!("o-{n}")).unwrap(),
                instrument: perp().id.clone(),
                side: Side::Buy,
                size: Size::Quote(Notional::new(amount)),
                kind: OrderKind::Market,
                created_at: candle(0, ["1", "1", "1", "1"]).close_time,
            })
            .unwrap()
        };
        let mut b = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut b, 0, ["1000", "1000", "1000", "1000"]).await;
        b.submit(quote(1, dec!(4))).await.unwrap();
        b.submit(quote(2, dec!(40))).await.unwrap();
        let f = bar(&mut b, 1, ["1000", "1000", "1000", "1000"]).await;
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].order_id.as_str(), "o-2");
        assert_eq!(f[0].qty, Qty::new(dec!(0.04)));
        assert!(b.open_orders().is_empty());
    }

    /// Halted: a new order refused, back to trading: accepted. A
    /// delisting at 3h: a resting order survives until an event at or
    /// after 3h cancels it, then new orders are refused (spot parity).
    #[tokio::test]
    async fn halts_and_delistings_refuse_and_cancel_orders() {
        let id = perp().id.clone();
        let limit = |n: u32, after: i64| {
            Order::new(OrderSpec {
                id: OrderId::new(format!("o-{n}")).unwrap(),
                instrument: id.clone(),
                side: Side::Buy,
                size: Size::Base(Qty::new(dec!(0.01))),
                kind: OrderKind::Limit {
                    price: Price::new(dec!(20000)),
                    tif: bot_core::TimeInForce::Gtc,
                },
                created_at: candle(after, ["1", "1", "1", "1"]).close_time,
            })
            .unwrap()
        };
        let mut b = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        let status = |trading| MarketEvent::TradingStatus {
            instrument: id.clone(),
            trading,
            ts: candle(0, ["1", "1", "1", "1"]).close_time,
        };
        b.settle(&status(false)).await.unwrap();
        assert!(b.submit(limit(1, 0)).await.is_err());
        b.settle(&status(true)).await.unwrap();
        b.submit(limit(2, 0)).await.unwrap();
        b.settle(&MarketEvent::Delisting {
            instrument: id.clone(),
            at: Some(Timestamp::from_millis(3 * 3_600_000)),
            ts: candle(0, ["1", "1", "1", "1"]).close_time,
        })
        .await
        .unwrap();
        bar(&mut b, 1, ["30000", "30000", "30000", "30000"]).await;
        assert_eq!(b.open_orders().len(), 1, "not yet");
        bar(&mut b, 3, ["30000", "30000", "30000", "30000"]).await;
        assert!(b.open_orders().is_empty(), "cancelled at 3h");
        assert!(b.submit(limit(3, 3)).await.is_err());
    }

    /// Same long, LP 27,108.43. A stop sell at 26,000 (below LP) and a
    /// bar reaching 25,000: the venue liquidates at LP before the stop
    /// can trigger (and cancels it), so the loss stops at the margin:
    /// wallet 6,985 as above, not 6,985 + 3,000 − 4,000 − 13 = 5,972 from
    /// a stop fill past it. A market sell on a bar that opens gapped below
    /// LP: liquidated too. A market sell at an open above LP, the bar
    /// breaching later: fills at that open (28,000, fee 14) → 6,985 +
    /// 3,000 − 2,000 − 14 = 7,971, no liquidation.
    #[tokio::test]
    async fn no_fill_past_the_liquidation_price_beats_the_liquidation() {
        let stop = |n: u32, at: &str, after: i64| {
            Order::new(OrderSpec {
                id: OrderId::new(format!("o-{n}")).unwrap(),
                instrument: perp().id.clone(),
                side: Side::Sell,
                size: Size::Base(Qty::new(dec!(1))),
                kind: OrderKind::StopMarket {
                    stop: Price::new(at.parse().unwrap()),
                },
                created_at: candle(after, ["1", "1", "1", "1"]).close_time,
            })
            .unwrap()
        };
        let long = || async {
            let mut b = broker(dec!(10000), 10, MarginMode::Isolated);
            bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
            b.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
            bar(&mut b, 1, ["30000", "30000", "29000", "29000"]).await;
            b
        };
        let mut b = long().await;
        b.submit(stop(2, "26000", 1)).await.unwrap();
        let f = bar(&mut b, 2, ["29000", "29000", "25000", "25500"]).await;
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].order_id.as_str(), "liq-1");
        assert_eq!(f[0].price, Price::new(dec!(27108.4)));
        assert!(b.position(&perp().id).is_flat());
        assert!(b.open_orders().is_empty(), "the stop went with it");
        assert_eq!(b.wallet(), Notional::new(dec!(6985)));

        let mut b = long().await;
        b.submit(market(2, Side::Sell, dec!(1), 1)).await.unwrap();
        let f = bar(&mut b, 2, ["26000", "26000", "25000", "25500"]).await;
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].order_id.as_str(), "liq-1");
        assert_eq!(b.wallet(), Notional::new(dec!(6985)));

        let mut b = long().await;
        b.submit(market(2, Side::Sell, dec!(1), 1)).await.unwrap();
        let f = bar(&mut b, 2, ["28000", "28000", "25000", "25500"]).await;
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].order_id.as_str(), "o-2");
        assert_eq!(b.wallet(), Notional::new(dec!(7971)));
    }

    /// Same long, LP 27,108.43. Bar 2's trade low 27,000 would breach,
    /// but its mark bar's low is 27,500: no liquidation (the venue checks
    /// mark). Bar 3: trade low 27,200 wouldn't, mark low 27,100 does →
    /// liquidated. A mark bar of another bar time is ignored.
    #[tokio::test]
    async fn liquidation_follows_the_mark_price_bar() {
        let mark = |i: i64, ohlc: [&str; 4]| MarketEvent::Mark(candle(i, ohlc));
        let mut b = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        b.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut b, 1, ["30000", "30000", "29000", "29000"]).await;
        b.settle(&mark(2, ["29000", "29000", "27500", "28000"]))
            .await
            .unwrap();
        assert!(
            bar(&mut b, 2, ["29000", "29000", "27000", "28000"])
                .await
                .is_empty()
        );
        b.settle(&mark(3, ["28000", "28000", "27100", "27900"]))
            .await
            .unwrap();
        let f = bar(&mut b, 3, ["28000", "28000", "27200", "27900"]).await;
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].order_id.as_str(), "liq-1");
        // Stale mark bar (bar 3) at bar 4: the trade bar decides again.
        let mut b = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        b.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        b.settle(&mark(0, ["30000", "30000", "29900", "30000"]))
            .await
            .unwrap();
        let f = bar(&mut b, 1, ["30000", "30000", "27000", "28000"]).await;
        assert_eq!(f.len(), 2, "fill + liquidation on the trade bar");
    }

    /// Isolated 5x short 1 @ 30,000 (fee 15): margin 6,000, wallet 3,985.
    /// Funding 0.01% at mark 30,500: the short receives 3.05 into its
    /// margin. Buy back @ 29,000 (fee 14.5): +1,000 → wallet 10,973.55 =
    /// 10,000 − 15 + 3.05 + 1,000 − 14.5.
    #[tokio::test]
    async fn isolated_short_receives_funding_and_profits_on_a_fall() {
        let mut b = broker(dec!(10000), 5, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        b.submit(market(1, Side::Sell, dec!(1), 0)).await.unwrap();
        bar(&mut b, 1, ["30000", "30000", "30000", "30000"]).await;
        assert_eq!(b.position(&perp().id).qty(), Qty::new(dec!(-1)));
        assert_eq!(b.wallet(), Notional::new(dec!(3985)));
        b.settle(&MarketEvent::Funding {
            instrument: perp().id.clone(),
            rate: dec!(0.0001),
            mark: Price::new(dec!(30500)),
            ts: Timestamp::from_millis(2 * 3_600_000),
        })
        .await
        .unwrap();
        assert_eq!(b.isolated_margin(&perp().id), Notional::new(dec!(6003.05)));
        b.submit(market(2, Side::Buy, dec!(1), 1)).await.unwrap();
        bar(&mut b, 2, ["29000", "29000", "29000", "29000"]).await;
        assert!(b.position(&perp().id).is_flat());
        assert_eq!(b.wallet(), Notional::new(dec!(10973.55)));
        assert_eq!(
            b.position(&perp().id).realized_pnl(),
            Notional::new(dec!(973.55))
        );
    }

    /// Cross 10x, wallet 5,000: long 1 @ 30,000 → wallet 4,985, LP =
    /// (4985 − 30000)/(0.004 − 1) = 25,115.46…; a low of 25,200 survives,
    /// 25,000 liquidates at 25,115.4: loss 4,884.6 leaves 100.4; clearance
    /// (313.9425) capped at it → fee 100.4, wallet 0.
    #[tokio::test]
    async fn cross_long_is_liquidated_against_the_whole_wallet() {
        let mut b = broker(dec!(5000), 10, MarginMode::Cross);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        b.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut b, 1, ["30000", "30000", "29000", "29000"]).await;
        assert_eq!(b.wallet(), Notional::new(dec!(4985)));
        assert!(
            bar(&mut b, 2, ["29000", "29000", "25200", "25300"])
                .await
                .is_empty()
        );
        let f = bar(&mut b, 3, ["25300", "25300", "25000", "25100"]).await;
        assert_eq!(f[0].price, Price::new(dec!(25115.4)));
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(100.4))));
        assert_eq!(b.wallet(), Notional::ZERO);
        assert!(b.position(&perp().id).is_flat());
    }

    /// Isolated 10x, wallet 10,000, long 1 @ 30,000 (fee 15): the account
    /// is wallet 6,985, margin 3,000, the position (basis 30,000, realized
    /// −15), mark 31,000 (6,985 + 3,000 = 10,000 − 15 adds up). A fresh
    /// broker restored from it shows the same, prices liquidation the
    /// same (27,108.43…) and trades on alike: selling 1 @ 31,000 (fee
    /// 15.5) leaves 10,969.5 in both.
    #[tokio::test]
    async fn a_restored_isolated_account_trades_on_like_the_original() {
        let mut a = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut a, 0, ["30000", "30000", "30000", "30000"]).await;
        a.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut a, 1, ["30000", "31000", "29900", "31000"]).await;
        let saved = a.account();
        let id = perp().id.clone();
        assert_eq!(
            saved,
            MarginAccount {
                initial: Notional::new(dec!(10000)),
                transferred: Notional::ZERO,
                absorbed: Notional::ZERO,
                wallet: Notional::new(dec!(6985)),
                isolated: [(id.clone(), Notional::new(dec!(3000)))].into(),
                positions: vec![
                    Position::from_parts(
                        id.clone(),
                        Qty::new(dec!(1)),
                        Notional::new(dec!(30000)),
                        Notional::new(dec!(-15)),
                    )
                    .unwrap()
                ],
                marks: [(id.clone(), Price::new(dec!(31000)))].into(),
                terms: [(
                    id.clone(),
                    SavedTerms {
                        leverage: 10,
                        mode: MarginMode::Isolated
                    }
                )]
                .into(),
                next_liq: 1,
            }
        );
        let mut b = broker(dec!(10000), 10, MarginMode::Isolated);
        b.restore_paper_account(PaperAccount::Margin(saved.clone()))
            .unwrap();
        assert_eq!(b.account(), saved);
        assert_eq!(b.liquidation_price(&id), a.liquidation_price(&id));
        for x in [&mut a, &mut b] {
            x.submit(market(2, Side::Sell, dec!(1), 1)).await.unwrap();
            bar(x, 2, ["31000", "31000", "31000", "31000"]).await;
            assert_eq!(x.wallet(), Notional::new(dec!(10969.5)));
        }
        assert_eq!(a.account(), b.account());
    }

    /// Cross 10x, wallet 5,000, long 1 @ 30,000: wallet 4,985 restored,
    /// liquidation still at 25,115.46… and taken alike at 25,115.4 (wallet
    /// 0 in both).
    #[tokio::test]
    async fn a_restored_cross_account_is_liquidated_alike() {
        let mut a = broker(dec!(5000), 10, MarginMode::Cross);
        bar(&mut a, 0, ["30000", "30000", "30000", "30000"]).await;
        a.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut a, 1, ["30000", "30000", "29000", "29000"]).await;
        let mut b = broker(dec!(5000), 10, MarginMode::Cross);
        b.restore_account(a.account()).unwrap();
        assert_eq!(b.wallet(), Notional::new(dec!(4985)));
        let id = perp().id.clone();
        assert_eq!(
            b.liquidation_price(&id).unwrap().get().round_dp(2),
            dec!(25115.46)
        );
        for x in [&mut a, &mut b] {
            let f = bar(x, 2, ["25300", "25300", "25000", "25100"]).await;
            assert_eq!(f[0].price, Price::new(dec!(25115.4)));
            assert_eq!(x.wallet(), Notional::ZERO);
        }
        assert_eq!(a.account(), b.account());
    }

    /// The CFD gap (short 10 @ 100 at 5x from 300, closed out at 200):
    /// the account pays 1,004.50 and the wallet floors at 0, so 704.50 is
    /// absorbed: 0 + 0 = 300 + 704.50 − 1,004.50 adds up, and the account
    /// restores.
    #[tokio::test]
    async fn what_the_venue_absorbed_is_saved_and_adds_up() {
        let mut a = cfd_broker(dec!(300), 5);
        bar(&mut a, 0, ["100", "100", "100", "100"]).await;
        a.submit(market(1, Side::Sell, dec!(10), 0)).await.unwrap();
        bar(&mut a, 1, ["100", "100", "100", "100"]).await;
        bar(&mut a, 2, ["200", "200", "200", "200"]).await;
        let saved = a.account();
        assert_eq!(saved.absorbed, Notional::new(dec!(704.50)));
        assert_eq!(saved.wallet, Notional::ZERO);
        assert_eq!(saved.next_liq, 2);
        assert_eq!(
            saved.positions[0].realized_pnl(),
            Notional::new(dec!(-1004.50))
        );
        cfd_broker(dec!(300), 5).restore_account(saved).unwrap();
    }

    /// What a margin restore refuses: another starting wallet; an open
    /// position under other leverage or margin mode (its margin was sized
    /// under the saved terms); a wallet that doesn't add up (6,986 instead
    /// of 6,985); isolated margin with no open isolated position; a spot
    /// account; a broker that already traded. Once flat, the terms may
    /// change.
    #[tokio::test]
    async fn a_margin_restore_refuses_what_would_not_add_up() {
        let mut a = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut a, 0, ["30000", "30000", "30000", "30000"]).await;
        a.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut a, 1, ["30000", "31000", "29900", "31000"]).await;
        let saved = a.account();
        let refused = |r: Result<(), ExchangeError>| {
            assert!(matches!(r, Err(ExchangeError::PaperBooks(_))), "{r:?}")
        };
        refused(broker(dec!(20000), 10, MarginMode::Isolated).restore_account(saved.clone()));
        refused(broker(dec!(10000), 5, MarginMode::Isolated).restore_account(saved.clone()));
        refused(broker(dec!(10000), 10, MarginMode::Cross).restore_account(saved.clone()));
        let mut off = saved.clone();
        off.wallet = Notional::new(dec!(6986));
        refused(broker(dec!(10000), 10, MarginMode::Isolated).restore_account(off));
        let mut stray = saved.clone();
        stray.positions.clear();
        stray.wallet = Notional::new(dec!(10000));
        refused(broker(dec!(10000), 10, MarginMode::Isolated).restore_account(stray));
        refused(a.restore_account(saved.clone()));
        refused(
            broker(dec!(10000), 10, MarginMode::Isolated).restore_paper_account(
                PaperAccount::Spot(crate::paper::SpotAccount {
                    cash: None,
                    positions: vec![],
                    last_close: Default::default(),
                }),
            ),
        );
        a.submit(market(2, Side::Sell, dec!(1), 1)).await.unwrap();
        bar(&mut a, 2, ["31000", "31000", "31000", "31000"]).await;
        broker(dec!(10000), 5, MarginMode::Cross)
            .restore_account(a.account())
            .unwrap();
    }

    /// Isolated 10x, wallet 10,000, long 1 @ 30,000 (fee 15): margin
    /// 3,000, wallet 6,985, LP 27,108.4. Nothing to remove at mark 30,000
    /// (initial margin 3,000). +1,000 → margin 4,000, wallet 5,985, LP
    /// (4000 − 30000)/(0.004 − 1) = 26,104.41…: a low of 27,000 (old LP
    /// breached) survives. At mark 29,000 (UPNL −1,000, initial 2,900)
    /// 4,000 − 1,000 − 2,900 = 100 may leave: 100.01 refused, 100 → margin
    /// 3,900, wallet 6,085, LP (3900 − 30000)/(−0.996) = 26,204.81… →
    /// liquidated at 26,204.8: loss 3,795.2 leaves 104.8, clearance
    /// capped → fee 104.8, wallet stays 6,085. A profit counts: long at
    /// 31,000 lets 900 go; at 60,000 only the 2,100 left in its margin
    /// (never below 0). Refused: flat, zero, more than the wallet,
    /// cross, a CFD.
    #[tokio::test]
    async fn isolated_margin_can_be_added_and_removed() {
        let id = perp().id.clone();
        let n = |x: Decimal| Notional::new(x);
        let mut b = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        assert!(b.adjust_margin(&id, n(dec!(100))).await.is_err(), "flat");
        b.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut b, 1, ["30000", "30000", "30000", "30000"]).await;
        assert_eq!(b.wallet(), n(dec!(6985)));
        assert!(b.adjust_margin(&id, n(dec!(-0.01))).await.is_err());
        assert!(b.adjust_margin(&id, Notional::ZERO).await.is_err());
        assert!(b.adjust_margin(&id, n(dec!(6985.01))).await.is_err());
        b.adjust_margin(&id, n(dec!(1000))).await.unwrap();
        assert_eq!(
            (b.wallet(), b.isolated_margin(&id)),
            (n(dec!(5985)), n(dec!(4000)))
        );
        assert!(
            bar(&mut b, 2, ["30000", "30000", "27000", "29000"])
                .await
                .is_empty()
        );
        assert!(b.adjust_margin(&id, n(dec!(-100.01))).await.is_err());
        b.adjust_margin(&id, n(dec!(-100))).await.unwrap();
        assert_eq!(
            (b.wallet(), b.isolated_margin(&id)),
            (n(dec!(6085)), n(dec!(3900)))
        );
        let f = bar(&mut b, 3, ["29000", "29000", "26000", "26500"]).await;
        assert_eq!(f[0].price, Price::new(dec!(26204.8)));
        assert_eq!(f[0].fee, Fee::Quote(n(dec!(104.8))));
        assert_eq!(b.wallet(), n(dec!(6085)));
        assert!(b.position(&id).is_flat());

        // In profit: long 1 @ 30,000, close 31,000 → UPNL +1,000, initial
        // 3,100: 3,000 + 1,000 − 3,100 = 900 may leave.
        let mut g = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut g, 0, ["30000", "30000", "30000", "30000"]).await;
        g.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut g, 1, ["30000", "31000", "30000", "31000"]).await;
        assert!(g.adjust_margin(&id, n(dec!(-900.01))).await.is_err());
        g.adjust_margin(&id, n(dec!(-900))).await.unwrap();
        assert_eq!(g.isolated_margin(&id), n(dec!(2100)));
        // A large profit: close 60,000 → UPNL +30,000, initial 6,000; the
        // rule above would free 27,000 − 900, but only the 2,100 left in
        // the position's margin can go (margin never below 0).
        bar(&mut g, 2, ["31000", "60000", "31000", "60000"]).await;
        assert!(g.adjust_margin(&id, n(dec!(-2100.01))).await.is_err());
        g.adjust_margin(&id, n(dec!(-2100))).await.unwrap();
        assert_eq!(g.isolated_margin(&id), Notional::ZERO);

        let mut c = broker(dec!(10000), 10, MarginMode::Cross);
        bar(&mut c, 0, ["30000", "30000", "30000", "30000"]).await;
        c.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut c, 1, ["30000", "30000", "30000", "30000"]).await;
        assert!(c.adjust_margin(&id, n(dec!(100))).await.is_err(), "cross");
        let mut e = etoro_cfd_broker();
        let cfd_id = cfd().id.clone();
        assert!(e.adjust_margin(&cfd_id, n(dec!(100))).await.is_err(), "CFD");
    }

    /// Wallet 10,000, 10x, long 1 @ 30,000 (fee 15). Cross: wallet 9,985,
    /// initial margin 3,000 → 6,985 may leave at 30,000; at 31,000 still
    /// 6,985 (the +1,000 unrealized stays); at 29,000 only 5,985.
    /// Isolated: the 3,000 sits in the position, the wallet's 6,985 is
    /// free. A deposit adds to the wallet.
    #[tokio::test]
    async fn transfers_leave_margin_and_unrealized_profit_behind() {
        let n = |x: Decimal| Notional::new(x);
        let mut c = broker(dec!(10000), 10, MarginMode::Cross);
        bar(&mut c, 0, ["30000", "30000", "30000", "30000"]).await;
        c.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut c, 1, ["30000", "30000", "30000", "30000"]).await;
        assert_eq!(c.wallet(), n(dec!(9985)));
        assert!(c.withdraw(n(dec!(6985.01))).is_err());
        bar(&mut c, 2, ["30000", "31000", "30000", "31000"]).await;
        assert!(c.withdraw(n(dec!(6985.01))).is_err(), "profit stays");
        bar(&mut c, 3, ["31000", "31000", "29000", "29000"]).await;
        assert!(c.withdraw(n(dec!(5985.01))).is_err());
        c.withdraw(n(dec!(5985))).unwrap();
        assert_eq!(c.wallet(), n(dec!(4000)));
        c.deposit(n(dec!(500))).unwrap();
        assert_eq!(c.wallet(), n(dec!(4500)));
        assert!(c.withdraw(Notional::ZERO).is_err());

        let mut i = broker(dec!(10000), 10, MarginMode::Isolated);
        bar(&mut i, 0, ["30000", "30000", "30000", "30000"]).await;
        i.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut i, 1, ["30000", "30000", "30000", "30000"]).await;
        assert!(i.withdraw(n(dec!(6985.01))).is_err());
        i.withdraw(n(dec!(6985))).unwrap();
        assert_eq!(
            (i.wallet(), i.isolated_margin(&perp().id)),
            (Notional::ZERO, n(dec!(3000)))
        );
    }

    /// Per-symbol terms: AAA isolated 10x, ZZZ cross 10x, wallet 8,000.
    /// Long 1 @ 30,000 each (fee 15 each): AAA's 3,000 moves to its
    /// position → wallet 4,970. ZZZ's cross LP counts only that wallet:
    /// (4970 − 30000)/(0.004 − 1) = 25,130.52… (had AAA's margin counted:
    /// 22,118.47…). A low of 25,200 survives, 25,000 liquidates ZZZ at
    /// 25,130.5: loss 4,869.5 leaves 100.5, clearance (314.13…) capped →
    /// fee 100.5, wallet 0. AAA keeps its position and its 3,000.
    #[tokio::test]
    async fn isolated_and_cross_symbols_share_the_wallet_not_the_margin() {
        let mk = |sym: &str| {
            Instrument::new(InstrumentSpec {
                id: format!("binance-usdm:{sym}USDT").parse().unwrap(),
                base: bot_core::Asset::new(sym).unwrap(),
                ..(*perp()).clone()
            })
            .unwrap()
        };
        let (a, z) = (mk("AAA"), mk("ZZZ"));
        let terms = |mode| PerpTerms {
            leverage: 10,
            mode,
            brackets: brackets(),
            close_out: None,
        };
        let mut b = PerpPaperBroker::new(
            vec![a.clone(), z.clone()],
            HashMap::from([
                (a.id.clone(), terms(MarginMode::Isolated)),
                (z.id.clone(), terms(MarginMode::Cross)),
            ]),
            Box::new(NextOpenFillModel),
            Box::new(BpsSlippage::new(dec!(0)).unwrap()),
            Box::new(RateFee::new(dec!(0.0002), dec!(0.0005), FeeAsset::Quote).unwrap()),
            Notional::new(dec!(8000)),
            dec!(0.0125),
        )
        .unwrap();
        let on = |i: &Instrument, n: i64, ohlc: [&str; 4]| {
            MarketEvent::Candle(
                bot_core::Candle::new(bot_core::CandleSpec {
                    instrument: i.id.clone(),
                    ..candle(n, ohlc).into()
                })
                .unwrap(),
            )
        };
        let buy = |n: u32, i: &Instrument| {
            Order::new(OrderSpec {
                id: OrderId::new(format!("o-{n}")).unwrap(),
                instrument: i.id.clone(),
                side: Side::Buy,
                size: Size::Base(Qty::new(dec!(1))),
                kind: OrderKind::Market,
                created_at: candle(0, ["1", "1", "1", "1"]).close_time,
            })
            .unwrap()
        };
        let flat = ["30000", "30000", "30000", "30000"];
        for i in [&a, &z] {
            b.settle(&on(i, 0, flat)).await.unwrap();
        }
        b.submit(buy(1, &a)).await.unwrap();
        b.submit(buy(2, &z)).await.unwrap();
        for i in [&a, &z] {
            b.settle(&on(i, 1, flat)).await.unwrap();
        }
        assert_eq!(b.wallet(), Notional::new(dec!(4970)));
        assert_eq!(b.isolated_margin(&a.id), Notional::new(dec!(3000)));
        // AAA may add only what ZZZ's cross margin (3,000) leaves of the
        // wallet: 4,970 − 3,000 = 1,970 (Binance: -4050 past it).
        assert!(
            b.adjust_margin(&a.id, Notional::new(dec!(1970.01)))
                .await
                .is_err()
        );
        b.settle(&on(&a, 2, flat)).await.unwrap();
        let held = b
            .settle(&on(&z, 2, ["30000", "30000", "25200", "25300"]))
            .await
            .unwrap();
        assert!(held.is_empty());
        b.settle(&on(&a, 3, flat)).await.unwrap();
        let f = b
            .settle(&on(&z, 3, ["25300", "25300", "25000", "25100"]))
            .await
            .unwrap();
        assert_eq!(f[0].price, Price::new(dec!(25130.5)));
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(100.5))));
        assert_eq!(b.wallet(), Notional::ZERO);
        assert!(b.position(&z.id).is_flat());
        assert_eq!(b.position(&a.id).qty(), Qty::new(dec!(1)));
        assert_eq!(b.isolated_margin(&a.id), Notional::new(dec!(3000)));
    }

    /// Two cross 10x longs, wallet 8,000: 1 AAA and 1 ZZZ @ 30,000 (fee
    /// 15 each) → wallet 7,970. AAA marks 40,000: UPNL +10,000,
    /// maintenance 160. ZZZ's LP = (7970 − 160 + 10000 − 30000)/(0.004 −
    /// 1) = 12,238.95…, sold at 12,238.9: loss 17,761.1; margin left =
    /// 7,970 + 10,000 − 17,761.1 = 208.9, clearance 152.98625 fits →
    /// wallet 7,970 − 17,761.1 − 152.98625 = −9,944.08625, equity with
    /// AAA's profit 55.91375 (the old floor at 0 gave away 9,944.09).
    #[tokio::test]
    async fn a_cross_loss_covered_by_other_profits_is_not_forgiven() {
        let mk = |sym: &str| {
            Instrument::new(InstrumentSpec {
                id: format!("binance-usdm:{sym}USDT").parse().unwrap(),
                base: bot_core::Asset::new(sym).unwrap(),
                ..(*perp()).clone()
            })
            .unwrap()
        };
        let (a, z) = (mk("AAA"), mk("ZZZ"));
        let terms = PerpTerms {
            leverage: 10,
            mode: MarginMode::Cross,
            brackets: brackets(),
            close_out: None,
        };
        let mut b = PerpPaperBroker::new(
            vec![a.clone(), z.clone()],
            HashMap::from([(a.id.clone(), terms.clone()), (z.id.clone(), terms)]),
            Box::new(NextOpenFillModel),
            Box::new(BpsSlippage::new(dec!(0)).unwrap()),
            Box::new(RateFee::new(dec!(0.0002), dec!(0.0005), FeeAsset::Quote).unwrap()),
            Notional::new(dec!(8000)),
            dec!(0.0125),
        )
        .unwrap();
        let on = |i: &Instrument, n: i64, ohlc: [&str; 4]| {
            MarketEvent::Candle(
                bot_core::Candle::new(bot_core::CandleSpec {
                    instrument: i.id.clone(),
                    ..candle(n, ohlc).into()
                })
                .unwrap(),
            )
        };
        let buy = |n: u32, i: &Instrument| {
            Order::new(OrderSpec {
                id: OrderId::new(format!("o-{n}")).unwrap(),
                instrument: i.id.clone(),
                side: Side::Buy,
                size: Size::Base(Qty::new(dec!(1))),
                kind: OrderKind::Market,
                created_at: candle(0, ["1", "1", "1", "1"]).close_time,
            })
            .unwrap()
        };
        let flat = ["30000", "30000", "30000", "30000"];
        for i in [&a, &z] {
            b.settle(&on(i, 0, flat)).await.unwrap();
        }
        b.submit(buy(1, &a)).await.unwrap();
        b.submit(buy(2, &z)).await.unwrap();
        for i in [&a, &z] {
            b.settle(&on(i, 1, flat)).await.unwrap();
        }
        assert_eq!(b.wallet(), Notional::new(dec!(7970)));
        b.settle(&on(&a, 2, ["40000", "40000", "40000", "40000"]))
            .await
            .unwrap();
        let f = b
            .settle(&on(&z, 2, ["30000", "30000", "12000", "12500"]))
            .await
            .unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].price, Price::new(dec!(12238.9)));
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(152.98625))));
        assert_eq!(b.wallet(), Notional::new(dec!(-9944.08625)));
        assert_eq!(b.position(&a.id).qty(), Qty::new(dec!(1)));
    }

    /// Isolated 2x, wallet 1,000: long 10 @ 100 (fee 0.5) → margin 500,
    /// wallet 499.5. At 60 (liquidation 50.2, safe), flipping by selling
    /// 30 to short 20 would take 600 margin, get back 500 − 400 loss −
    /// 0.9 fee = 99.1: needs 500.9 > 499.5 → refused (counting only the
    /// growth, 10 × 60 / 2 + fee = 300.9, would have let it through and
    /// left the wallet at −1.4). Selling 29 (short 19) needs 570 − 99.13 =
    /// 470.87 → accepted; filled at 60: wallet 28.63, margin 570.
    #[tokio::test]
    async fn a_losing_flip_needs_margin_net_of_what_the_close_returns() {
        let mut b = broker(dec!(1000), 2, MarginMode::Isolated);
        bar(&mut b, 0, ["100", "100", "100", "100"]).await;
        b.submit(market(1, Side::Buy, dec!(10), 0)).await.unwrap();
        bar(&mut b, 1, ["100", "100", "60", "60"]).await;
        assert_eq!(b.wallet(), Notional::new(dec!(499.5)));
        assert!(b.position(&perp().id).qty().is_positive());
        assert!(b.submit(market(2, Side::Sell, dec!(30), 1)).await.is_err());
        b.submit(market(3, Side::Sell, dec!(29), 1)).await.unwrap();
        bar(&mut b, 2, ["60", "60", "60", "60"]).await;
        assert_eq!(b.position(&perp().id).qty(), Qty::new(dec!(-19)));
        assert_eq!(b.wallet(), Notional::new(dec!(28.63)));
        assert_eq!(b.isolated_margin(&perp().id), Notional::new(dec!(570)));
        // Short 19 @ 60 (liquidation 89.64). At 85, buying 25 flips to a
        // smaller long 6: the close returns 570 − 475 − 1.0625 fee =
        // 93.9375, the long needs 255 → 161.06 > 28.63 → refused, though
        // the position shrinks (19 → 6). Buying 19 only closes: accepted.
        bar(&mut b, 3, ["60", "85", "60", "85"]).await;
        assert!(b.submit(market(4, Side::Buy, dec!(25), 3)).await.is_err());
        assert!(b.submit(market(5, Side::Buy, dec!(19), 3)).await.is_ok());
    }

    /// 3,015 (3,000 margin + 15 fee) needed on 1,000 → refused. At 25x, 1
    /// BTC (30,000 notional, tier 1: 50x) is fine but 2 (60,000, tier 2:
    /// 20x) isn't. Leverage above the first tier's 50x is refused at build.
    #[tokio::test]
    async fn refuses_orders_past_margin_or_bracket_leverage() {
        let mut b = broker(dec!(1000), 10, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        assert!(b.submit(market(1, Side::Buy, dec!(1), 0)).await.is_err());
        let mut b = broker(dec!(100000), 25, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        assert!(b.submit(market(1, Side::Sell, dec!(1), 0)).await.is_ok());
        assert!(b.submit(market(2, Side::Buy, dec!(3), 0)).await.is_err());
        let p = perp();
        let terms = HashMap::from([(
            p.id.clone(),
            PerpTerms {
                leverage: 60,
                mode: MarginMode::Isolated,
                brackets: brackets(),
                close_out: None,
            },
        )]);
        assert!(
            PerpPaperBroker::new(
                vec![p],
                terms,
                Box::new(NextOpenFillModel),
                Box::new(BpsSlippage::new(dec!(0)).unwrap()),
                Box::new(RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap()),
                Notional::new(dec!(1000)),
                dec!(0.0125),
            )
            .is_err()
        );
    }

    /// Long 1. A reduce-only sell of 2 would flip: refused; a reduce-only
    /// buy adds to the long: refused. A plain sell of 0.6 and a reduce-only
    /// sell of 1, both filled at the next open in that order: the second
    /// is clipped to the 0.4 left → flat, never short.
    #[tokio::test]
    async fn reduce_only_never_opens_or_flips() {
        let ro = |n: u32, side: Side, q: Decimal| market(n, side, q, 1).with_reduce_only().unwrap();
        let mut b = broker(dec!(100000), 5, MarginMode::Isolated);
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        b.submit(market(1, Side::Buy, dec!(1), 0)).await.unwrap();
        bar(&mut b, 1, ["30000", "30000", "30000", "30000"]).await;
        assert!(b.submit(ro(2, Side::Sell, dec!(2))).await.is_err());
        assert!(b.submit(ro(3, Side::Buy, dec!(0.5))).await.is_err());
        b.submit(market(4, Side::Sell, dec!(0.6), 1)).await.unwrap();
        b.submit(ro(5, Side::Sell, dec!(1))).await.unwrap();
        let f = bar(&mut b, 2, ["30000", "30000", "30000", "30000"]).await;
        let sold: Vec<Decimal> = f.iter().map(|f| f.qty.get()).collect();
        assert_eq!(sold, vec![dec!(0.6), dec!(0.4)]);
        assert!(b.position(&perp().id).is_flat());
    }

    /// A CFD on the test id, tick 0.01, unit 0.001.
    fn cfd() -> Instrument {
        Instrument::new(InstrumentSpec {
            class: AssetClass::Cfd,
            tick_size: Price::new(dec!(0.01)),
            ..(*perp()).clone()
        })
        .unwrap()
    }

    /// eToro-like: 0.15% each way, no slippage, `leverage`, `wallet`.
    fn cfd_broker(wallet: Decimal, leverage: u32) -> PerpPaperBroker {
        let i = cfd();
        PerpPaperBroker::new(
            vec![i.clone()],
            HashMap::from([(i.id.clone(), PerpTerms::cfd(leverage).unwrap())]),
            Box::new(NextOpenFillModel),
            Box::new(BpsSlippage::new(dec!(0)).unwrap()),
            Box::new(RateFee::new(dec!(0.0015), dec!(0.0015), FeeAsset::Quote).unwrap()),
            Notional::new(wallet),
            dec!(0),
        )
        .unwrap()
    }

    /// Short 10 at 100, 1x: margin 1,000 + fee 1.50 → wallet 998.50;
    /// close-out at 150. High 149: nothing. A bar opening at 140 and
    /// reaching 151 closes it at 150: loss 500, fee 2.25 → 998.50 + 1,000
    /// − 500 − 2.25 = 1,496.25.
    #[tokio::test]
    async fn a_cfd_short_is_closed_out_at_half_its_margin() {
        let mut b = cfd_broker(dec!(2000), 1);
        bar(&mut b, 0, ["100", "100", "100", "100"]).await;
        b.submit(market(1, Side::Sell, dec!(10), 0)).await.unwrap();
        bar(&mut b, 1, ["100", "100", "100", "100"]).await;
        assert_eq!(b.wallet(), Notional::new(dec!(998.50)));
        assert_eq!(b.liquidation_price(&cfd().id), Some(Price::new(dec!(150))));
        assert!(
            bar(&mut b, 2, ["120", "149", "119", "140"])
                .await
                .is_empty()
        );
        let f = bar(&mut b, 3, ["140", "151", "139", "145"]).await;
        assert_eq!(f.len(), 1);
        assert_eq!((f[0].side, f[0].price), (Side::Buy, Price::new(dec!(150))));
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(2.25))));
        assert!(b.position(&cfd().id).is_flat());
        assert_eq!(b.wallet(), Notional::new(dec!(1496.25)));
    }

    /// A 1x long is the real share on eToro: never closed out. Long 10 at
    /// 100 falls to a low of 40 (past 50, where a CFD long would go):
    /// still held, no fill; a 2x long is a CFD, closed out at 75.
    #[tokio::test]
    async fn a_1x_long_is_never_closed_out() {
        let mut b = cfd_broker(dec!(2000), 1);
        bar(&mut b, 0, ["100", "100", "100", "100"]).await;
        b.submit(market(1, Side::Buy, dec!(10), 0)).await.unwrap();
        bar(&mut b, 1, ["100", "100", "100", "100"]).await;
        assert_eq!(b.liquidation_price(&cfd().id), None);
        assert!(bar(&mut b, 2, ["90", "90", "40", "45"]).await.is_empty());
        assert_eq!(b.position(&cfd().id).qty(), Qty::new(dec!(10)));

        let mut l = cfd_broker(dec!(2000), 2);
        bar(&mut l, 0, ["100", "100", "100", "100"]).await;
        l.submit(market(1, Side::Buy, dec!(10), 0)).await.unwrap();
        bar(&mut l, 1, ["100", "100", "100", "100"]).await;
        assert_eq!(l.liquidation_price(&cfd().id), Some(Price::new(dec!(75))));
    }

    /// Short 10 at 100, 1x (wallet 998.50 after margin 1,000 + fee 1.50):
    /// a 0.80 dividend charges the short gross: 8 → wallet 990.50,
    /// realized −1.50 (fee) − 8 = −9.50, margin and units untouched,
    /// close-out still 150. A
    /// long 10 under `long_paid` 0.7 receives 10 × 0.8 × 0.7 = 5.6.
    #[tokio::test]
    async fn a_cfd_dividend_moves_the_wallet() {
        let div = || {
            MarketEvent::CorporateAction(CorpAction::Dividend(
                bot_core::Dividend::new(bot_core::DividendSpec {
                    instrument: cfd().id.clone(),
                    per_unit: dec!(0.8),
                    at: candle(2, ["1", "1", "1", "1"]).open_time,
                })
                .unwrap(),
            ))
        };
        let terms = DividendTerms::new(dec!(0.7), dec!(1)).unwrap();
        let mut b = cfd_broker(dec!(2000), 1).with_dividend_terms(terms);
        bar(&mut b, 0, ["100", "100", "100", "100"]).await;
        b.submit(market(1, Side::Sell, dec!(10), 0)).await.unwrap();
        bar(&mut b, 1, ["100", "100", "100", "100"]).await;
        b.settle(&div()).await.unwrap();
        assert_eq!(b.wallet(), Notional::new(dec!(990.50)));
        assert_eq!(b.isolated_margin(&cfd().id), Notional::new(dec!(1000)));
        let p = b.position(&cfd().id);
        assert_eq!(
            (p.qty(), p.realized_pnl()),
            (Qty::new(dec!(-10)), Notional::new(dec!(-9.5)))
        );
        assert_eq!(b.liquidation_price(&cfd().id), Some(Price::new(dec!(150))));

        let mut l = cfd_broker(dec!(2000), 1).with_dividend_terms(terms);
        bar(&mut l, 0, ["100", "100", "100", "100"]).await;
        l.submit(market(1, Side::Buy, dec!(10), 0)).await.unwrap();
        bar(&mut l, 1, ["100", "100", "100", "100"]).await;
        let before = l.wallet();
        l.settle(&div()).await.unwrap();
        assert_eq!(l.wallet(), before + Notional::new(dec!(5.6)));
    }

    /// The short above with a 10-for-1 split after it opens: −100 units,
    /// margin and wallet untouched, close-out at 15 (150 / 10). The same
    /// path on the new scale ends exactly as without the split: closed at
    /// 15, loss 5 × 100 = 500, fee 0.15% of 1,500 = 2.25 → 1,496.25.
    #[tokio::test]
    async fn a_split_changes_units_not_the_outcome() {
        let mut b = cfd_broker(dec!(2000), 1);
        bar(&mut b, 0, ["100", "100", "100", "100"]).await;
        b.submit(market(1, Side::Sell, dec!(10), 0)).await.unwrap();
        bar(&mut b, 1, ["100", "100", "100", "100"]).await;
        let split = bot_core::Split::new(bot_core::SplitSpec {
            instrument: cfd().id.clone(),
            ratio: dec!(10),
            at: candle(2, ["1", "1", "1", "1"]).open_time,
        })
        .unwrap();
        b.settle(&MarketEvent::CorporateAction(CorpAction::Split(split)))
            .await
            .unwrap();
        assert_eq!(b.position(&cfd().id).qty(), Qty::new(dec!(-100)));
        assert_eq!(b.isolated_margin(&cfd().id), Notional::new(dec!(1000)));
        assert_eq!(b.wallet(), Notional::new(dec!(998.50)));
        assert_eq!(b.liquidation_price(&cfd().id), Some(Price::new(dec!(15))));
        assert!(
            bar(&mut b, 2, ["12", "14.9", "11.9", "14"])
                .await
                .is_empty()
        );
        let f = bar(&mut b, 3, ["14", "15.1", "13.9", "14.5"]).await;
        assert_eq!((f[0].side, f[0].price), (Side::Buy, Price::new(dec!(15))));
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(2.25))));
        assert_eq!(b.wallet(), Notional::new(dec!(1496.25)));
    }

    /// Same short; the bar opens at 160, past the close-out: filled at the
    /// open, loss 600, fee 2.40 → 998.50 + 1,000 − 600 − 2.40 = 1,396.10.
    #[tokio::test]
    async fn a_gap_past_the_close_out_fills_at_the_open() {
        let mut b = cfd_broker(dec!(2000), 1);
        bar(&mut b, 0, ["100", "100", "100", "100"]).await;
        b.submit(market(1, Side::Sell, dec!(10), 0)).await.unwrap();
        bar(&mut b, 1, ["100", "100", "100", "100"]).await;
        let f = bar(&mut b, 2, ["160", "165", "158", "160"]).await;
        assert_eq!(f[0].price, Price::new(dec!(160)));
        assert_eq!(b.wallet(), Notional::new(dec!(1396.10)));
    }

    /// 5x: margin 200 + fee 1.50 from 300 → 98.50; close-out at 110. A gap
    /// to 200 loses 1,000 + fee 3.00, past the margin: the account pays
    /// (98.50 + 200 − 1,003 = −704.50) and floors at zero.
    #[tokio::test]
    async fn a_gap_can_cost_more_than_the_margin_but_not_below_zero() {
        let mut b = cfd_broker(dec!(300), 5);
        bar(&mut b, 0, ["100", "100", "100", "100"]).await;
        b.submit(market(1, Side::Sell, dec!(10), 0)).await.unwrap();
        bar(&mut b, 1, ["100", "100", "100", "100"]).await;
        assert_eq!(b.wallet(), Notional::new(dec!(98.50)));
        assert_eq!(b.liquidation_price(&cfd().id), Some(Price::new(dec!(110))));
        let f = bar(&mut b, 2, ["200", "200", "200", "200"]).await;
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(3.00))));
        assert!(b.position(&cfd().id).is_flat());
        assert_eq!(b.wallet(), Notional::ZERO);
    }

    /// eToro-like CFD broker with its fill model (touched limits run at
    /// market, stops and IOC refused) and 10 bps slippage, 1x, wallet 2,000.
    fn etoro_cfd_broker() -> PerpPaperBroker {
        let i = cfd();
        PerpPaperBroker::new(
            vec![i.clone()],
            HashMap::from([(i.id.clone(), PerpTerms::cfd(1).unwrap())]),
            Box::new(crate::paper::TouchFillModel),
            Box::new(BpsSlippage::new(dec!(10)).unwrap()),
            Box::new(RateFee::new(dec!(0.0015), dec!(0.0015), FeeAsset::Quote).unwrap()),
            Notional::new(dec!(2000)),
            dec!(0),
        )
        .unwrap()
    }

    fn cfd_order(n: u32, side: Side, qty: Decimal, kind: OrderKind) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new(format!("o-{n}")).unwrap(),
            instrument: cfd().id.clone(),
            side,
            size: Size::Base(Qty::new(qty)),
            kind,
            created_at: candle(0, ["1", "1", "1", "1"]).close_time,
        })
        .unwrap()
    }

    /// As the spot broker on eToro: a buy limit at 100, below the last
    /// close 101, touched (low 99.5) executes at market, 100 + 10 bps =
    /// 100.10, not capped back to 100. (At or above the last close it
    /// would have gone out as a market order.)
    #[tokio::test]
    async fn a_touched_cfd_limit_pays_slippage_past_its_limit() {
        let mut b = etoro_cfd_broker();
        bar(&mut b, 0, ["101", "101", "101", "101"]).await;
        let limit = OrderKind::Limit {
            price: Price::new(dec!(100)),
            tif: bot_core::TimeInForce::Gtc,
        };
        b.submit(cfd_order(1, Side::Buy, dec!(10), limit))
            .await
            .unwrap();
        let f = bar(&mut b, 1, ["101", "102", "99.5", "100"]).await;
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].price, Price::new(dec!(100.10)));
    }

    /// The fill model's refusals hold here too: eToro has no stops and no
    /// IOC limits (refused at submit, not left to expire unseen).
    #[tokio::test]
    async fn cfd_orders_etoro_cant_place_are_refused_at_submit() {
        let mut b = etoro_cfd_broker();
        bar(&mut b, 0, ["100", "100", "100", "100"]).await;
        let stop = OrderKind::StopMarket {
            stop: Price::new(dec!(110)),
        };
        let ioc = OrderKind::Limit {
            price: Price::new(dec!(99)),
            tif: bot_core::TimeInForce::Ioc,
        };
        for (n, kind) in [(1, stop), (2, ioc)] {
            assert!(matches!(
                b.submit(cfd_order(n, Side::Buy, dec!(1), kind)).await,
                Err(ExchangeError::Rejected(_))
            ));
        }
        assert!(b.open_orders().is_empty());
    }

    /// The live eToro CFD broker's rules (`check_cfd_order`) hold in paper:
    /// a short opens and closes at market only, and no order goes past
    /// flat (long 1: selling 2 refused; short 1: buying 2 refused). A
    /// resting buy from flat (a real long's `mit` live) is fine.
    #[tokio::test]
    async fn cfd_shorts_are_market_only_and_never_flip_in_one_order() {
        let mut b = etoro_cfd_broker();
        bar(&mut b, 0, ["100", "100", "100", "100"]).await;
        let limit = |p| OrderKind::Limit {
            price: Price::new(p),
            tif: bot_core::TimeInForce::Gtc,
        };
        let refused =
            |r: Result<OrderId, ExchangeError>| matches!(r, Err(ExchangeError::Rejected(_)));
        assert!(refused(
            b.submit(cfd_order(1, Side::Sell, dec!(1), limit(dec!(101))))
                .await
        ));
        b.submit(cfd_order(2, Side::Buy, dec!(1), limit(dec!(99))))
            .await
            .unwrap();
        b.cancel(OrderId::new("o-2").unwrap()).await.unwrap();
        b.submit(cfd_order(3, Side::Sell, dec!(1), OrderKind::Market))
            .await
            .unwrap();
        bar(&mut b, 1, ["100", "100", "100", "100"]).await;
        assert_eq!(b.position(&cfd().id).qty().get(), dec!(-1));
        assert!(refused(
            b.submit(cfd_order(4, Side::Buy, dec!(2), OrderKind::Market))
                .await
        ));
        assert!(refused(
            b.submit(cfd_order(5, Side::Buy, dec!(1), limit(dec!(99))))
                .await
        ));
        b.submit(cfd_order(6, Side::Buy, dec!(1), OrderKind::Market))
            .await
            .unwrap();
        bar(&mut b, 2, ["100", "100", "100", "100"]).await;
        b.submit(cfd_order(7, Side::Buy, dec!(1), OrderKind::Market))
            .await
            .unwrap();
        bar(&mut b, 3, ["100", "100", "100", "100"]).await;
        assert_eq!(b.position(&cfd().id).qty().get(), dec!(1));
        assert!(refused(
            b.submit(cfd_order(8, Side::Sell, dec!(2), OrderKind::Market))
                .await
        ));
    }

    /// The instrument's open-order cap (Binance `MAX_NUM_ORDERS`) refuses
    /// the order past it, as the venue does.
    #[tokio::test]
    async fn orders_past_the_open_order_cap_are_refused() {
        let capped = Instrument::new(InstrumentSpec {
            max_open_orders: Some(1),
            ..(*perp()).clone()
        })
        .unwrap();
        let mut b = PerpPaperBroker::new(
            vec![capped.clone()],
            HashMap::from([(
                capped.id.clone(),
                PerpTerms {
                    leverage: 10,
                    mode: MarginMode::Isolated,
                    brackets: brackets(),
                    close_out: None,
                },
            )]),
            Box::new(NextOpenFillModel),
            Box::new(BpsSlippage::new(dec!(0)).unwrap()),
            Box::new(RateFee::new(dec!(0.0002), dec!(0.0005), FeeAsset::Quote).unwrap()),
            Notional::new(dec!(10000)),
            dec!(0.0125),
        )
        .unwrap();
        bar(&mut b, 0, ["30000", "30000", "30000", "30000"]).await;
        let limit = |n, px| {
            Order::new(OrderSpec {
                id: OrderId::new(format!("o-{n}")).unwrap(),
                instrument: capped.id.clone(),
                side: Side::Buy,
                size: Size::Base(Qty::new(dec!(0.01))),
                kind: OrderKind::Limit {
                    price: Price::new(px),
                    tif: bot_core::TimeInForce::Gtc,
                },
                created_at: candle(0, ["1", "1", "1", "1"]).close_time,
            })
            .unwrap()
        };
        b.submit(limit(1, dec!(29000))).await.unwrap();
        assert!(matches!(
            b.submit(limit(2, dec!(28000))).await,
            Err(ExchangeError::Rejected(_))
        ));
    }

    /// A CFD can't be given bracket liquidation or cross margin.
    #[test]
    fn a_cfd_needs_its_close_out_terms() {
        let i = cfd();
        let mut terms = PerpTerms::cfd(2).unwrap();
        terms.close_out = None;
        let r = PerpPaperBroker::new(
            vec![i.clone()],
            HashMap::from([(i.id.clone(), terms)]),
            Box::new(NextOpenFillModel),
            Box::new(BpsSlippage::new(dec!(0)).unwrap()),
            Box::new(RateFee::new(dec!(0.0015), dec!(0.0015), FeeAsset::Quote).unwrap()),
            Notional::new(dec!(100)),
            dec!(0),
        );
        assert!(r.is_err());
    }

    /// Two market sells of a long ZZZ 9 at 100 (CFD 1x, no fees, wallet
    /// 100 after the buy): the first closes and frees 900, the second
    /// opens a short 9 needing 900, covered by what the close frees. They
    /// leave nothing: an AAA opening of 900 is refused (judged against
    /// the current position, both sells freed 900 and AAA got through).
    /// A second reduce-only close of the same position frees nothing.
    #[tokio::test]
    async fn orders_on_one_instrument_are_judged_after_the_earlier_ones() {
        let mk = |sym: &str| {
            Instrument::new(InstrumentSpec {
                id: format!("binance:{sym}USDT").parse().unwrap(),
                base: bot_core::Asset::new(sym).unwrap(),
                ..(*cfd()).clone()
            })
            .unwrap()
        };
        let (a, z) = (mk("AAA"), mk("ZZZ"));
        let broker = || {
            PerpPaperBroker::new(
                vec![a.clone(), z.clone()],
                HashMap::from([
                    (a.id.clone(), PerpTerms::cfd(1).unwrap()),
                    (z.id.clone(), PerpTerms::cfd(1).unwrap()),
                ]),
                Box::new(NextOpenFillModel),
                Box::new(BpsSlippage::new(dec!(0)).unwrap()),
                Box::new(RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap()),
                Notional::new(dec!(1000)),
                dec!(0),
            )
            .unwrap()
        };
        let on = |i: &Instrument, n: i64| {
            MarketEvent::Candle(
                bot_core::Candle::new(bot_core::CandleSpec {
                    instrument: i.id.clone(),
                    ..candle(n, ["100", "100", "100", "100"]).into()
                })
                .unwrap(),
            )
        };
        let order = |n: u32, i: &Instrument, side: Side, after: i64| {
            Order::new(OrderSpec {
                id: OrderId::new(format!("o-{n}")).unwrap(),
                instrument: i.id.clone(),
                side,
                size: Size::Base(Qty::new(dec!(9))),
                kind: OrderKind::Market,
                created_at: candle(after, ["1", "1", "1", "1"]).close_time,
            })
            .unwrap()
        };
        let held = || async {
            let mut b = broker();
            for i in [&a, &z] {
                b.settle(&on(i, 0)).await.unwrap();
            }
            b.submit(order(1, &z, Side::Buy, 0)).await.unwrap();
            b.settle(&on(&a, 1)).await.unwrap();
            b.settle(&on(&z, 1)).await.unwrap();
            assert_eq!(b.wallet(), Notional::new(dec!(100)));
            b
        };
        let mut b = held().await;
        b.submit(order(2, &z, Side::Sell, 1)).await.unwrap();
        b.submit(order(3, &z, Side::Sell, 1)).await.unwrap();
        assert!(b.submit(order(4, &a, Side::Buy, 1)).await.is_err());
        b.settle(&on(&a, 2)).await.unwrap();
        b.settle(&on(&z, 2)).await.unwrap();
        assert_eq!(b.position(&z.id).qty(), Qty::new(dec!(-9)));
        assert_eq!(b.wallet(), Notional::new(dec!(100)));

        let mut b = held().await;
        for n in [2, 3] {
            b.submit(order(n, &z, Side::Sell, 1).with_reduce_only().unwrap())
                .await
                .unwrap();
        }
        assert!(b.submit(order(4, &a, Side::Buy, 1)).await.is_ok());
        assert!(b.submit(order(5, &a, Side::Buy, 1)).await.is_err());
    }

    /// A rotation in one decision: close ZZZ (held 9 at 100, all the
    /// margin but 100) and open AAA 9 at 100. Live, the market close fills
    /// first and frees the margin; here AAA is accepted on what the earlier
    /// close will free, and fills even though AAA's bar settles before
    /// ZZZ's. CFD 1x, no fees: wallet 1,000 → 100 after ZZZ, 100 again
    /// after the rotation; a third opening counting on nothing is refused.
    #[tokio::test]
    async fn a_rotation_counts_the_margin_an_earlier_market_close_frees() {
        let mk = |sym: &str| {
            Instrument::new(InstrumentSpec {
                id: format!("binance:{sym}USDT").parse().unwrap(),
                base: bot_core::Asset::new(sym).unwrap(),
                ..(*cfd()).clone()
            })
            .unwrap()
        };
        let (a, z) = (mk("AAA"), mk("ZZZ"));
        let mut b = PerpPaperBroker::new(
            vec![a.clone(), z.clone()],
            HashMap::from([
                (a.id.clone(), PerpTerms::cfd(1).unwrap()),
                (z.id.clone(), PerpTerms::cfd(1).unwrap()),
            ]),
            Box::new(NextOpenFillModel),
            Box::new(BpsSlippage::new(dec!(0)).unwrap()),
            Box::new(RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap()),
            Notional::new(dec!(1000)),
            dec!(0),
        )
        .unwrap();
        let on = |i: &Instrument, n: i64, p: &str| {
            MarketEvent::Candle(
                bot_core::Candle::new(bot_core::CandleSpec {
                    instrument: i.id.clone(),
                    ..candle(n, [p, p, p, p]).into()
                })
                .unwrap(),
            )
        };
        let order = |n: u32, i: &Instrument, side: Side, after: i64| {
            Order::new(OrderSpec {
                id: OrderId::new(format!("o-{n}")).unwrap(),
                instrument: i.id.clone(),
                side,
                size: Size::Base(Qty::new(dec!(9))),
                kind: OrderKind::Market,
                created_at: candle(after, ["1", "1", "1", "1"]).close_time,
            })
            .unwrap()
        };
        for i in [&a, &z] {
            b.settle(&on(i, 0, "100")).await.unwrap();
        }
        b.submit(order(1, &z, Side::Buy, 0)).await.unwrap();
        b.settle(&on(&a, 1, "100")).await.unwrap();
        b.settle(&on(&z, 1, "100")).await.unwrap();
        assert_eq!(b.wallet(), Notional::new(dec!(100)));
        b.submit(order(2, &z, Side::Sell, 1).with_reduce_only().unwrap())
            .await
            .unwrap();
        b.submit(order(3, &a, Side::Buy, 1)).await.unwrap();
        // Nothing frees margin for a second opening.
        assert!(b.submit(order(4, &a, Side::Buy, 1)).await.is_err());
        let first = b.settle(&on(&a, 2, "100")).await.unwrap();
        assert_eq!(first.len(), 1, "AAA fills on the close sent before it");
        b.settle(&on(&z, 2, "100")).await.unwrap();
        assert_eq!(b.position(&a.id).qty(), Qty::new(dec!(9)));
        assert!(b.position(&z.id).is_flat());
        assert_eq!(b.wallet(), Notional::new(dec!(100)));
    }
}
