use crate::{DataDir, DataError, Delisting, EarnModel, KlineFeed, listing};
use async_trait::async_trait;
use bot_core::{
    AssetClass, Candle, Instrument, InstrumentId, Interval, MarketEvent, Notional, Position,
    Timestamp,
};
use exchange::paper::{
    BpsSlippage, FeeModel, FeeTable, NextOpenFillModel, PaperBroker, PerpPaperBroker, PerpTerms,
    RateFee, SpotAccount, SpotCash, TouchFillModel, VolumeFillModel,
};
use exchange::{Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use std::collections::HashMap;
use std::time::Duration;

/// How the backtest's paper broker trades: its fee and slippage models and
/// the quote it starts with.
#[derive(Clone, Copy, Debug)]
pub struct PaperConfig {
    pub fees: RateFee,
    pub slippage: BpsSlippage,
    /// The broker's starting balance (buys beyond it are refused) and the
    /// report's starting equity.
    pub initial_cash: Notional,
}

/// Backtest venue: cached candles as the feed, a [`PaperBroker`] with the
/// default [`NextOpenFillModel`] as the broker. The engine can't tell it
/// from a live provider, which is the point (invariant 3).
///
/// The broker trades from the initial cash in the first instrument's quote
/// asset and refuses buys it can't cover, as Binance would. The report
/// values everything in that one quote, so a universe mixing quote assets
/// gets its other-quoted orders refused.
pub struct BacktestProvider {
    instruments: Vec<Instrument>,
    candles: Vec<Candle>,
    /// Bars before the start, replayed first as backfill (history, no
    /// decisions, no fills).
    warmup: Vec<Candle>,
    /// Non-candle events (delistings), merged in by time.
    events: Vec<MarketEvent>,
    paper: PaperConfig,
    earn: Option<EarnModel>,
    /// eToro's order model ([`TouchFillModel`]) instead of the default.
    touch_fills: bool,
    /// Caps each fill at this share of its bar's volume
    /// ([`VolumeFillModel`]); `None`: uncapped.
    max_volume_share: Option<rust_decimal::Decimal>,
    perp: Option<PerpSetup>,
    /// Spot and perpetuals together (`with_hedge`).
    hedge: Option<HedgeSetup>,
    /// Share of a dividend booked (`with_dividends`); gross by default.
    dividend_terms: bot_core::DividendTerms,
    /// Interest credited on idle cash by the report (`with_cash_interest`).
    cash_interest: Option<crate::CashInterest>,
    /// Fees per instrument (`with_fees`), in place of `paper.fees`.
    fee_table: Option<FeeTable>,
    /// What the spot broker starts holding (`with_opening`): a replay
    /// starting mid-run from the books.
    opening: Option<Opening>,
}

/// A spot broker's starting state for a run that begins mid-way (a replay
/// seeded from a live run's books): positions as the books held them at
/// the start, realized P&L included, and the quote cash then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opening {
    pub positions: Vec<Position>,
    /// Quote balance at the start.
    pub cash: Notional,
}

/// The futures side of a spot + perpetual backtest (see
/// [`BacktestProvider::with_hedge`]).
#[derive(Clone, Debug)]
pub struct HedgeSetup {
    pub perp: PerpSetup,
    /// The USDⓈ-M wallet, apart from the spot cash (`PaperConfig::initial_cash`).
    pub wallet: Notional,
    /// Futures fees (quote), apart from spot's.
    pub fees: RateFee,
}

/// Margin settings for a perpetual backtest.
#[derive(Clone, Debug)]
pub struct PerpSetup {
    /// Leverage, margin mode and brackets per instrument.
    pub terms: HashMap<InstrumentId, PerpTerms>,
    /// Liquidation clearance fee rate assumed (`0.0125`): Binance's varies
    /// by symbol and isn't published per trade.
    pub clearance: bot_core::Decimal,
}

impl BacktestProvider {
    pub fn new(instruments: Vec<Instrument>, candles: Vec<Candle>, paper: PaperConfig) -> Self {
        Self {
            instruments,
            candles,
            warmup: Vec::new(),
            events: Vec::new(),
            paper,
            earn: None,
            dividend_terms: bot_core::DividendTerms::GROSS,
            cash_interest: None,
            touch_fills: false,
            max_volume_share: None,
            perp: None,
            hedge: None,
            fee_table: None,
            opening: None,
        }
    }

    /// Starts the spot broker holding `opening` instead of flat with all
    /// of `PaperConfig::initial_cash` (`replay`: a run explained from
    /// mid-way, its positions taken from the books). Realized P&L comes
    /// along, so a strategy that sizes from it (`reinvest`) sees what the
    /// live one saw. Spot only: a margined broker's isolated margins and
    /// wallet aren't in the books, so `broker()` refuses an opening with an
    /// open position on a perpetual or hedge run; a flat one's `cash`
    /// becomes the perpetual wallet (a hedge: its spot cash; the futures
    /// wallet stays `HedgeSetup::wallet`).
    pub fn with_opening(mut self, opening: Opening) -> Self {
        self.opening = Some(opening);
        self
    }

    /// The spot account `opening` stands for: its cash balance, and the
    /// transfer that makes the money identity hold (`SpotAccount`:
    /// balance = initial + transferred + Σ (realized − basis)).
    fn opening_account(&self, quote: bot_core::Asset, o: &Opening) -> SpotAccount {
        let flows: Notional = o
            .positions
            .iter()
            .map(|p| p.realized_pnl() - p.cost_basis())
            .sum();
        SpotAccount {
            cash: Some(SpotCash {
                asset: quote,
                initial: self.paper.initial_cash,
                transferred: o.cash - self.paper.initial_cash - flows,
                balance: o.cash,
            }),
            positions: o.positions.clone(),
            last_close: Default::default(),
        }
    }

    /// The cash a margined broker starts with: the opening's (a replay
    /// seeded flat from the books mid-run) if any, else
    /// `PaperConfig::initial_cash`. The perpetual wallet (and a hedge's
    /// spot cash) take it: dropping it started a replay at the configured
    /// cash, not the books' (0 when the run's config held none → every
    /// opening refused).
    fn start_cash(&self) -> Notional {
        self.opening
            .as_ref()
            .map_or(self.paper.initial_cash, |o| o.cash)
    }

    /// Refuses an opening with an open position on a margined run (see
    /// [`with_opening`](Self::with_opening)).
    fn refuse_margined_opening(&self) -> Result<(), ExchangeError> {
        match &self.opening {
            Some(o) if o.positions.iter().any(|p| !p.is_flat()) => Err(ExchangeError::PaperBooks(
                "a run seeded with open positions is spot only: a margined account's \
                     wallet and isolated margins aren't in the books"
                    .into(),
            )),
            _ => Ok(()),
        }
    }

    /// Charges each instrument's fee from `table` instead of the one
    /// rate in [`PaperConfig::fees`] (eToro: $1 per stock order, a rate on
    /// crypto). Applies to the spot and the perpetual broker, not to a
    /// hedge's futures side (its own fees).
    pub fn with_fees(mut self, table: FeeTable) -> Self {
        self.fee_table = Some(table);
        self
    }

    /// The broker's fee model: the table if set, else the one rate.
    fn fees(&self) -> Box<dyn FeeModel> {
        match &self.fee_table {
            Some(t) => Box::new(t.clone()),
            None => Box::new(self.paper.fees),
        }
    }

    /// Trades the spot instruments on a [`PaperBroker`] from
    /// `initial_cash` and the perpetuals on a [`PerpPaperBroker`] from
    /// `setup.wallet`, in one run: two wallets, as Binance keeps them,
    /// never transferred between. The report starts from both together.
    pub fn with_hedge(mut self, setup: HedgeSetup) -> Self {
        self.hedge = Some(setup);
        self
    }

    /// Trades the (perpetual) instruments on a [`PerpPaperBroker`]: margin
    /// from `initial_cash` as the wallet, with `setup`'s terms. Funding
    /// comes in as `MarketEvent::Funding` (see [`with_events`](Self::with_events)).
    pub fn with_perp(mut self, setup: PerpSetup) -> Self {
        self.perp = Some(setup);
        self
    }

    /// Trades every instrument as a CFD at `leverage` (eToro shorts): the
    /// cached instruments, same filters, re-classed [`AssetClass::Cfd`], on
    /// a [`PerpPaperBroker`] with [`PerpTerms::cfd`] (closed out at half a
    /// position's margin; no clearance fee). The fill model stays the
    /// provider's ([`with_touch_fills`](Self::with_touch_fills) for eToro).
    /// No funding: overnight fees and dividends are not replayed.
    pub fn as_cfds(mut self, leverage: u32) -> Result<Self, ExchangeError> {
        let mut terms = HashMap::new();
        for i in &mut self.instruments {
            let spec = bot_core::InstrumentSpec {
                class: AssetClass::Cfd,
                ..(**i).clone()
            };
            *i =
                Instrument::new(spec).map_err(|_| ExchangeError::Rejected("bad CFD instrument"))?;
            terms.insert(i.id.clone(), PerpTerms::cfd(leverage)?);
        }
        self.perp = Some(PerpSetup {
            terms,
            clearance: bot_core::Decimal::ZERO,
        });
        Ok(self)
    }

    /// Merges extra market events (funding settlements, …) into the replay
    /// by time; at equal times they come before the bars.
    pub fn with_events(mut self, events: Vec<MarketEvent>) -> Self {
        self.events.extend(events);
        self.events.sort_by_key(MarketEvent::ts);
        self
    }

    /// Keeps `earn.ratio` of the cash out of what buys may spend, as a live
    /// run sweeping it into Simple Earn does, and values its interest at
    /// the assumed `earn.apr` in the report (see [`EarnModel`]).
    /// Fills spot orders with eToro's model ([`TouchFillModel`]: a limit is
    /// market-if-touched, IOC limits and stops refused), as an eToro run
    /// trades.
    pub fn with_touch_fills(mut self) -> Self {
        self.touch_fills = true;
        self
    }

    /// Lets an order fill only on a bar where it is at most `share` of the
    /// volume traded ([`VolumeFillModel`]: all or nothing, a bigger order
    /// waits). `share` in (0, 1].
    pub fn with_max_volume_share(
        mut self,
        share: rust_decimal::Decimal,
    ) -> Result<Self, &'static str> {
        VolumeFillModel::new(NextOpenFillModel, share)?;
        self.max_volume_share = Some(share);
        Ok(self)
    }

    /// The fill model every paper broker of this provider uses.
    fn fill_model(&self) -> Box<dyn exchange::paper::FillModel> {
        fn capped<M: exchange::paper::FillModel + Copy + 'static>(
            m: M,
            share: Option<rust_decimal::Decimal>,
        ) -> Box<dyn exchange::paper::FillModel> {
            // The share was checked in `with_max_volume_share`.
            match share.map(|s| VolumeFillModel::new(m, s)) {
                Some(Ok(v)) => Box::new(v),
                _ => Box::new(m),
            }
        }
        if self.touch_fills {
            capped(TouchFillModel, self.max_volume_share)
        } else {
            capped(NextOpenFillModel, self.max_volume_share)
        }
    }

    pub fn with_earn(mut self, earn: EarnModel) -> Self {
        self.earn = Some(earn);
        self
    }

    /// The earn model, if any.
    pub fn earn(&self) -> Option<EarnModel> {
        self.earn
    }

    /// Replays the announced delistings of `list` that concern this
    /// universe, at their announcement times, and drops every candle
    /// opening at or after a delisting (a reused symbol's later bars
    /// belong to another coin). See [`crate::read_delistings`].
    pub fn with_delistings(mut self, list: &[Delisting]) -> Self {
        for d in list {
            if !self.instruments.iter().any(|i| i.id == d.instrument) {
                continue;
            }
            let gone = |c: &Candle| c.instrument == d.instrument && c.open_time >= d.at;
            self.candles.retain(|c| !gone(c));
            self.warmup.retain(|c| !gone(c));
            self.events.push(d.event());
        }
        self
    }

    /// Replays the splits of `list` that concern this universe at their
    /// times, as a live run's split watch delivers them: the engine and
    /// broker put positions, orders and history on the new scale (see
    /// [`bot_core::Split`]). The cached bars stay as the venue served them.
    /// Returns how many apply, for the run's notes.
    pub fn with_splits(mut self, list: &[bot_core::Split]) -> (Self, usize) {
        let mut n = 0;
        for s in list {
            if self.instruments.iter().any(|i| i.id == s.instrument) {
                self.events.push(bot_core::MarketEvent::CorporateAction(
                    bot_core::CorpAction::Split(s.clone()),
                ));
                n += 1;
            }
        }
        self.events.sort_by_key(bot_core::MarketEvent::ts);
        (self, n)
    }

    /// Replays the dividends of `lists` that concern this universe at
    /// their cuts, booked under `terms` by the broker and the report alike
    /// (see [`bot_core::Dividend`]). Returns, per list that concerns the
    /// universe, its first symbol, how many dividends apply and from when
    /// the list is complete, for the run's notes.
    pub fn with_dividends(
        mut self,
        lists: &[crate::DividendList],
        terms: bot_core::DividendTerms,
    ) -> (Self, Vec<(bot_core::Symbol, usize, bot_core::Timestamp)>) {
        let mut notes = Vec::new();
        for l in lists {
            let mine: Vec<&bot_core::Dividend> = l
                .dividends
                .iter()
                .filter(|d| self.instruments.iter().any(|i| i.id == d.instrument))
                .collect();
            if self
                .instruments
                .iter()
                .any(|i| l.symbols.contains(i.id.symbol()))
            {
                notes.push((l.symbols[0].clone(), mine.len(), l.from));
            }
            for d in mine {
                self.events.push(bot_core::MarketEvent::CorporateAction(
                    bot_core::CorpAction::Dividend(d.clone()),
                ));
            }
        }
        self.events.sort_by_key(bot_core::MarketEvent::ts);
        self.dividend_terms = terms;
        (self, notes)
    }

    /// Credits the report's idle cash with `rate` (see
    /// [`crate::Report::compute_with_cash`]). The broker and the strategy
    /// never see it: interest a broker pays changes no order (a strategy
    /// sizing from its own books can't spend it, live or here).
    pub fn with_cash_interest(mut self, rate: crate::CashInterest) -> Self {
        self.cash_interest = Some(rate);
        self
    }

    /// The idle-cash rate, if any (for the report).
    pub fn cash_interest(&self) -> Option<&crate::CashInterest> {
        self.cash_interest.as_ref()
    }

    /// The dividend terms the broker books with (for the report).
    pub fn dividend_terms(&self) -> bot_core::DividendTerms {
        self.dividend_terms
    }

    /// Cuts each series at its first gap longer than `max_gap`, or at an
    /// end that comes more than `max_gap` before `to`, and delists it right
    /// there with no notice (see [`crate::cut_at_gaps`]). Gaps starting
    /// before the first backtest bar (inside the warm-up) are not cuts:
    /// the series came back, as a live run would see.
    pub fn cut_at_gaps(mut self, max_gap: Duration, to: Timestamp) -> Self {
        let start = self.candles.iter().map(|c| c.open_time).min();
        let mut all = std::mem::take(&mut self.warmup);
        all.append(&mut self.candles);
        let (kept, events) = listing::cut_at_gaps_from(all, max_gap, start, to);
        let (warmup, candles): (Vec<Candle>, Vec<Candle>) = kept
            .into_iter()
            .partition(|c| start.is_some_and(|s| c.open_time < s));
        self.warmup = warmup;
        self.candles = candles;
        self.events.extend(events);
        self
    }

    /// The delisting events this provider replays.
    pub fn events(&self) -> &[MarketEvent] {
        &self.events
    }

    /// Replays `candles` (bars before the backtest's first) as warm-up:
    /// they reach the strategy's history as backfill, as a live run's
    /// warm-up does, so the first decision sees the same history live
    /// would. The report starts after them.
    pub fn with_warmup(mut self, candles: Vec<Candle>) -> Self {
        self.warmup = candles;
        self
    }

    /// [`with_warmup`](Self::with_warmup) from the cache: per instrument,
    /// the last `bars` cached candles opening before `from`. Fewer if the
    /// cache doesn't reach back that far; see
    /// [`warmup_bars`](Self::warmup_bars).
    pub fn warm_up_from_cache(
        self,
        dir: &DataDir,
        interval: Interval,
        from: Timestamp,
        bars: usize,
    ) -> Result<Self, DataError> {
        // The last `bars` bars, however far back: a market that closes
        // (weekends, holidays) or an outage leaves fewer bars than hours.
        let mut warmup = Vec::new();
        for i in &self.instruments {
            let before = dir.load_klines(&i.id, interval, Timestamp::from_millis(0), from)?;
            let skip = before.len().saturating_sub(bars);
            warmup.extend(before.into_iter().skip(skip));
        }
        Ok(self.with_warmup(warmup))
    }

    /// Warm-up bars per instrument, in instrument order.
    pub fn warmup_bars(&self) -> Vec<(InstrumentId, usize)> {
        self.instruments
            .iter()
            .map(|i| {
                let n = self.warmup.iter().filter(|c| c.instrument == i.id).count();
                (i.id.clone(), n)
            })
            .collect()
    }

    /// Loads `ids` at `interval` with `from <= open_time < to` from the
    /// cache. Fails if any series or instrument was never fetched.
    pub fn from_cache(
        dir: &DataDir,
        ids: &[InstrumentId],
        interval: Interval,
        from: Timestamp,
        to: Timestamp,
        paper: PaperConfig,
    ) -> Result<Self, DataError> {
        let mut instruments = Vec::new();
        let mut candles = Vec::new();
        for id in ids {
            instruments.push(dir.read_instrument(id)?);
            candles.extend(dir.load_klines(id, interval, from, to)?);
        }
        Ok(Self::new(instruments, candles, paper))
    }

    /// Warm-up and decision bars together, for data checks
    /// ([`crate::suspect_moves`]): a bad bar in the warm-up feeds the
    /// first decisions too.
    pub fn all_candles(&self) -> impl Iterator<Item = &Candle> {
        self.warmup.iter().chain(&self.candles)
    }

    /// The candles this provider replays as decisions (warm-up excluded),
    /// in no particular order.
    pub fn candles(&self) -> &[Candle] {
        &self.candles
    }

    pub fn instruments(&self) -> &[Instrument] {
        &self.instruments
    }

    /// Quote the broker starts with (spot cash plus the futures wallet in
    /// a hedge); the report's starting equity.
    pub fn initial_cash(&self) -> Notional {
        self.paper.initial_cash + self.hedge.as_ref().map_or(Notional::ZERO, |h| h.wallet)
    }
}

#[async_trait]
impl Provider for BacktestProvider {
    fn id(&self) -> &str {
        "backtest"
    }

    fn asset_classes(&self) -> &[AssetClass] {
        if self.hedge.is_some() {
            &[AssetClass::Spot, AssetClass::Perpetual]
        } else if self.perp.is_some() && self.instruments.iter().any(|i| i.class == AssetClass::Cfd)
        {
            &[AssetClass::Cfd]
        } else if self.perp.is_some() {
            &[AssetClass::Perpetual]
        } else {
            // Owned inventory: crypto spot, or US stocks (Alpaca). T+1
            // settlement of a stock sale isn't modelled: proceeds are
            // spendable at once, as in a margin account.
            &[AssetClass::Spot, AssetClass::UsEquity]
        }
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        Ok(Box::new(KlineFeed::with_events(
            self.warmup.clone(),
            self.candles.clone(),
            self.events.clone(),
        )))
    }

    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
        if self.hedge.is_some() || self.perp.is_some() {
            self.refuse_margined_opening()?;
        }
        if let Some(h) = &self.hedge {
            let (perps, spots): (Vec<Instrument>, Vec<Instrument>) = self
                .instruments
                .iter()
                .cloned()
                .partition(|i| i.class == AssetClass::Perpetual);
            let perp = PerpPaperBroker::new(
                perps.clone(),
                h.perp.terms.clone(),
                self.fill_model(),
                Box::new(self.paper.slippage),
                Box::new(h.fees),
                h.wallet,
                h.perp.clearance,
            )?
            .with_dividend_terms(self.dividend_terms);
            let spot = PaperBroker::new(
                spots.clone(),
                self.fill_model(),
                Box::new(self.paper.slippage),
                self.fees(),
            )
            .with_dividend_terms(self.dividend_terms);
            let spot = match spots.first() {
                Some(i) => spot.with_cash(i.quote.clone(), self.start_cash()),
                None => spot,
            };
            return Ok(Box::new(crate::split::SplitBroker {
                spot,
                perp,
                perps: perps.iter().map(|i| i.id.clone()).collect(),
                spot_venue: spots.first().map(|i| i.id.venue().clone()),
                perp_venue: perps.first().map(|i| i.id.venue().clone()),
            }));
        }
        if let Some(perp) = &self.perp {
            return Ok(Box::new(
                PerpPaperBroker::new(
                    self.instruments.clone(),
                    perp.terms.clone(),
                    self.fill_model(),
                    Box::new(self.paper.slippage),
                    self.fees(),
                    self.start_cash(),
                    perp.clearance,
                )?
                .with_dividend_terms(self.dividend_terms),
            ));
        }
        let broker = PaperBroker::new(
            self.instruments.clone(),
            self.fill_model(),
            Box::new(self.paper.slippage),
            self.fees(),
        )
        .with_dividend_terms(self.dividend_terms);
        let mut broker = match self.instruments.first() {
            Some(i) => broker
                .with_cash(i.quote.clone(), self.paper.initial_cash)
                .with_earn_ratio(self.earn.map_or(bot_core::Decimal::ZERO, |e| e.ratio)),
            None => broker,
        };
        if let (Some(o), Some(i)) = (&self.opening, self.instruments.first()) {
            broker.restore_account(self.opening_account(i.quote.clone(), o))?;
        }
        Ok(Box::new(broker))
    }

    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        let InstrumentQuery::Ids(ids) = query;
        ids.iter()
            .map(|id| {
                self.instruments
                    .iter()
                    .find(|i| i.id == *id)
                    .cloned()
                    .ok_or_else(|| ExchangeError::UnknownInstrument(id.clone()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{HOUR, btcusdt, candle, temp_dir};
    use exchange::paper::{BpsSlippage, FeeAsset, RateFee};
    use rust_decimal_macros::dec;

    /// Bars at hours 0, 1, 2, then a 60-hour close, then 62, 63; `--from`
    /// at 64 with a 3-bar warm-up takes bars 2, 62, 63: the last three
    /// cached, not the last three hours (which hold only two).
    #[test]
    fn warm_up_takes_the_last_bars_across_a_closed_market() {
        let dir = DataDir::new(temp_dir("warmup-gap"));
        let id = btcusdt().id.clone();
        let bars: Vec<Candle> = [0, 1, 2, 62, 63]
            .iter()
            .map(|&i| candle(&id, i, ["100", "100", "100", "100"]))
            .collect();
        dir.write_klines(&id, Interval::H1, &bars).unwrap();
        let p = BacktestProvider::new(
            vec![btcusdt()],
            vec![],
            PaperConfig {
                fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
                slippage: BpsSlippage::zero(),
                initial_cash: Notional::new(dec!(1)),
            },
        )
        .warm_up_from_cache(&dir, Interval::H1, Timestamp::from_millis(64 * HOUR), 3)
        .unwrap();
        let opens: Vec<i64> = p
            .warmup
            .iter()
            .map(|c| c.open_time.as_millis() / HOUR)
            .collect();
        assert_eq!(opens, vec![2, 62, 63]);
    }

    fn sma_fixture() -> DataDir {
        DataDir::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sma_trend"
        ))
    }

    fn sma_paper() -> PaperConfig {
        PaperConfig {
            fees: RateFee::new(dec!(0.001), dec!(0.001), FeeAsset::Received).unwrap(),
            slippage: BpsSlippage::new(dec!(10)).unwrap(),
            initial_cash: Notional::new(dec!(1000)),
        }
    }

    fn two_btc() -> Opening {
        Opening {
            positions: vec![
                Position::from_parts(
                    btcusdt().id.clone(),
                    bot_core::Qty::new(dec!(2)),
                    Notional::new(dec!(200)),
                    Notional::ZERO,
                )
                .unwrap(),
            ],
            cash: Notional::new(dec!(50)),
        }
    }

    /// The broker starts with the opening's 2 BTC and 50 USDT, not the
    /// 1000 of `initial_cash`.
    #[tokio::test]
    async fn an_opening_seeds_the_spot_broker() {
        let p = BacktestProvider::new(vec![btcusdt()], vec![], sma_paper()).with_opening(two_btc());
        let b = p.broker().await.unwrap();
        assert_eq!(b.position(&btcusdt().id).qty(), bot_core::Qty::new(dec!(2)));
        let Some(exchange::paper::PaperAccount::Spot(a)) = b.paper_account() else {
            panic!("spot account expected");
        };
        assert_eq!(a.cash.unwrap().balance, Notional::new(dec!(50)));
    }

    /// A perpetual run with `initial_cash` 0 (a venue run's config holds
    /// none) seeded flat from the books with 500 USDT: one 2x isolated BTC
    /// perp. Before the fix the wallet stayed at `initial_cash` (0) and
    /// every opening was refused for margin.
    fn perp_setup() -> (Instrument, PerpSetup) {
        use bot_core::margin::{Bracket, Brackets, MarginMode};
        use bot_core::{AssetClass, InstrumentSpec};
        use exchange::paper::PerpTerms;
        let perp = Instrument::new(InstrumentSpec {
            class: AssetClass::Perpetual,
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let brackets = Brackets::new(vec![Bracket {
            floor: Notional::ZERO,
            cap: Notional::new(dec!(1000000)),
            max_leverage: 20,
            rate: dec!(0.004),
            cum: dec!(0),
        }])
        .unwrap();
        let setup = PerpSetup {
            terms: HashMap::from([(
                perp.id.clone(),
                PerpTerms {
                    leverage: 2,
                    mode: MarginMode::Isolated,
                    brackets,
                    close_out: None,
                },
            )]),
            clearance: dec!(0.0125),
        };
        (perp, setup)
    }

    fn flat_500() -> Opening {
        Opening {
            positions: vec![],
            cash: Notional::new(dec!(500)),
        }
    }

    fn no_cash() -> PaperConfig {
        PaperConfig {
            initial_cash: Notional::ZERO,
            ..sma_paper()
        }
    }

    #[tokio::test]
    async fn a_flat_opening_seeds_the_perpetual_wallet() {
        let (perp, setup) = perp_setup();
        let p = BacktestProvider::new(vec![perp], vec![], no_cash())
            .with_perp(setup)
            .with_opening(flat_500());
        let b = p.broker().await.unwrap();
        let Some(exchange::paper::PaperAccount::Margin(a)) = b.paper_account() else {
            panic!("margin account expected");
        };
        assert_eq!(a.wallet, Notional::new(dec!(500)));
    }

    /// Hedge run, same opening: the spot side starts with the 500 (the
    /// futures wallet is the hedge's own, 300). Before the fix: spot 0.
    #[tokio::test]
    async fn a_flat_opening_seeds_a_hedges_spot_cash() {
        let (perp, setup) = perp_setup();
        let p = BacktestProvider::new(vec![btcusdt(), perp], vec![], no_cash())
            .with_hedge(HedgeSetup {
                perp: setup,
                wallet: Notional::new(dec!(300)),
                fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
            })
            .with_opening(flat_500());
        let b = p.broker().await.unwrap();
        let c = b.quote_cash(&btcusdt().quote).unwrap();
        // Spendable = the spot side alone; held = spot 500 + wallet 300.
        assert_eq!(c.spendable, Notional::new(dec!(500)));
        assert_eq!(c.held, Notional::new(dec!(800)));
    }

    /// sma_trend from t4 of the sma_trend fixture (closes 100, 100, 100,
    /// 110 | 112, 105, 104; period 3), seeded long 2 BTC at cost 200: t4
    /// SMA(100, 110, 112) = 107.33, close 112 above, already long: no buy.
    /// t5 SMA(110, 112, 105) = 109, close 105 below: sell 2. t6 open 104 ×
    /// 0.999 = 103.896 → 103.89 (tick down): 2 × 103.89 = 207.78, fee
    /// 0.1% = 0.20778 USDT, realized 207.78 − 0.20778 − 200 = 7.57222.
    #[tokio::test]
    async fn a_seeded_strategy_sells_what_the_books_held() {
        let dir = sma_fixture();
        let id = btcusdt().id.clone();
        let p = BacktestProvider::from_cache(
            &dir,
            std::slice::from_ref(&id),
            Interval::H1,
            Timestamp::from_millis(4 * HOUR),
            Timestamp::from_millis(7 * HOUR),
            sma_paper(),
        )
        .unwrap()
        .warm_up_from_cache(&dir, Interval::H1, Timestamp::from_millis(4 * HOUR), 10)
        .unwrap()
        .with_opening(two_btc());
        let params = strategy::Params::from_toml(
            "coin = \"binance:BTCUSDT\"\nsma_period = 3\nquote_amount = \"100\"\n\
             fee = \"0.001\"\nslippage_bps = \"10\"",
        )
        .unwrap();
        let mut s = strategy::build("sma_trend", &params).unwrap();
        let config = engine::EngineConfig {
            whitelist: vec![id.clone()],
            history_len: 10,
            ..Default::default()
        };
        let r = engine::run(&p, s.as_mut(), params, &config).await.unwrap();
        assert_eq!(r.fills.len(), 1, "{:?}", r.fills);
        let f = &r.fills[0];
        assert_eq!(f.side, bot_core::Side::Sell);
        assert_eq!(f.ts, Timestamp::from_millis(6 * HOUR));
        assert_eq!(f.price, bot_core::Price::new(dec!(103.89)));
        assert_eq!(f.qty, bot_core::Qty::new(dec!(2)));
        assert!(r.positions[0].is_flat());
        assert_eq!(r.positions[0].realized_pnl(), Notional::new(dec!(7.57222)));
    }
}
