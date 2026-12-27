use crate::Params;
use bot_core::{
    Asset, Candle, Filing, IndicatorValue, Instrument, InstrumentId, Order, Position, SeriesId,
    Signal, Timestamp,
};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// A strategy's only window to the world (invariant 5): the trading
/// universe, positions, open orders, rolling candle history, params, and a
/// way to submit signals. It holds no broker, provider, or network handle.
///
/// History holds data up to and including the current event and nothing
/// later (invariant 2): the engine adds each event before calling the
/// strategy, and there is no way to reach ahead. Positions are the broker's,
/// copied in by the engine after each fill.
///
/// The engine updates a context through [`driver`]. Those functions are
/// public because the engine is another crate; a strategy calling them only
/// corrupts its own view, since the broker remains the source of truth.
#[derive(Debug)]
pub struct Context {
    now: Option<Timestamp>,
    instruments: BTreeMap<InstrumentId, Instrument>,
    positions: HashMap<InstrumentId, Position>,
    open_orders: Vec<Order>,
    cancelling: Vec<Order>,
    history: HashMap<InstrumentId, VecDeque<Candle>>,
    history_len: usize,
    /// Bumped when an instrument's history is rewritten in place (a
    /// split): a script's candle mirror can't tell that from its ends.
    rewrites: HashMap<InstrumentId, u64>,
    delisting: HashMap<InstrumentId, Timestamp>,
    halted: std::collections::HashSet<InstrumentId>,
    /// Closed for the session (`MarketEvent::MarketSession`).
    closed: std::collections::HashSet<InstrumentId>,
    /// Market-wide series (`MarketEvent::Indicator`), oldest day first.
    /// Shared so a script's per-hook snapshot copies no value.
    indicators: HashMap<SeriesId, VecDeque<std::sync::Arc<IndicatorValue>>>,
    /// Regulatory filings per instrument (`MarketEvent::Filing`), oldest
    /// known first, at most [`FILINGS_KEPT`] each. Shared so a script's
    /// per-hook snapshot copies no filing.
    filings: HashMap<InstrumentId, VecDeque<std::sync::Arc<Filing>>>,
    /// Per instrument, per 8-K item: when the newest filing reporting it
    /// became known. Unbounded by design (a handful of items per issuer):
    /// a gate must not forget a bankruptcy because later filings pushed it
    /// out of `filings`. Shared (copy on write) with script snapshots.
    filed_items: HashMap<InstrumentId, std::sync::Arc<HashMap<String, Timestamp>>>,
    /// Quote assets whose USD peg is broken (`MarketEvent::Depeg`).
    /// Shared (copy on write) with script snapshots.
    depegged: std::sync::Arc<std::collections::HashSet<Asset>>,
    params: Params,
    outbox: Vec<Signal>,
}

/// Filings kept per instrument in [`Context::filings`]: an issuer files a
/// few 8-Ks a year, so this spans years; the gates read
/// [`Context::filed`], which never forgets.
pub const FILINGS_KEPT: usize = 32;

impl Context {
    /// Time of the current event; `None` before the first one (`on_start`).
    pub fn now(&self) -> Option<Timestamp> {
        self.now
    }

    /// Reference data for an instrument in the universe, for asset-class math
    /// (notional, rounding) that must not be redone by hand (invariant 4).
    pub fn instrument(&self, id: &InstrumentId) -> Option<&Instrument> {
        self.instruments.get(id)
    }

    /// The tradable universe (the whitelist), ordered by id.
    pub fn instruments(&self) -> impl Iterator<Item = &Instrument> {
        self.instruments.values()
    }

    /// Current position; flat if never traded.
    pub fn position(&self, id: &InstrumentId) -> Position {
        self.positions
            .get(id)
            .cloned()
            .unwrap_or_else(|| Position::flat(id.clone()))
    }

    /// The strategy's orders still open on `id`, as of the broker's last
    /// settle (before this event's signals were routed). Their ids are what
    /// `Signal::Cancel` takes.
    pub fn open_orders(&self, id: &InstrumentId) -> impl Iterator<Item = &Order> {
        self.open_orders.iter().filter(move |o| o.instrument == *id)
    }

    /// The strategy's orders on `id` it has cancelled that may still fill
    /// (as of the last settle): a venue confirms a cancel, and reports any
    /// fill that beat it, only later. Until this and `open_orders` are both
    /// empty, a fill on `id` can still arrive. Never cancel these again.
    pub fn cancelling_orders(&self, id: &InstrumentId) -> impl Iterator<Item = &Order> {
        self.cancelling.iter().filter(move |o| o.instrument == *id)
    }

    /// Closed candles for `id`, oldest first, ending with the current one.
    /// At most `history_len` long.
    pub fn history(
        &self,
        id: &InstrumentId,
    ) -> impl DoubleEndedIterator<Item = &Candle> + ExactSizeIterator + Clone {
        self.history.get(id).map(VecDeque::iter).unwrap_or_default()
    }

    /// How often `id`'s history was rewritten in place (splits), for
    /// copies of it that sync by appending.
    #[cfg_attr(not(any(feature = "rhai", feature = "lua")), allow(dead_code))]
    pub(crate) fn history_rewrites(&self, id: &InstrumentId) -> u64 {
        self.rewrites.get(id).copied().unwrap_or(0)
    }

    /// Most recent closed candle for `id`.
    pub fn last_candle(&self, id: &InstrumentId) -> Option<&Candle> {
        self.history.get(id).and_then(VecDeque::back)
    }

    /// When the venue will stop trading `id`, if it announced a delisting
    /// (`MarketEvent::Delisting`). From the announcement the engine refuses
    /// new buys of it, and from a set time before this it sells the
    /// holding itself; at this time its candles stop. A strategy should
    /// leave it before, and not wait for its candles once it has passed.
    pub fn delisting(&self, id: &InstrumentId) -> Option<Timestamp> {
        self.delisting.get(id).copied()
    }

    /// Whether `id` has stopped trading: delisted, and that time passed.
    /// Its last candle is final; a strategy must not wait for another.
    pub fn delisted(&self, id: &InstrumentId) -> bool {
        match (self.delisting(id), self.now) {
            (Some(at), Some(now)) => now >= at,
            _ => false,
        }
    }

    /// Whether the venue reports `id` halted (`MarketEvent::TradingStatus`):
    /// no orders taken and no candles until it resumes. Don't wait for its
    /// candle, don't trade it, keep what is held.
    pub fn halted(&self, id: &InstrumentId) -> bool {
        self.halted.contains(id)
    }

    /// Whether `id`'s market is closed for the session
    /// (`MarketEvent::MarketSession`): orders are still taken and wait for
    /// the open; no candles come while it stays closed (but a bar that
    /// closes as the market does, a daily bar, still arrives).
    pub fn closed(&self, id: &InstrumentId) -> bool {
        self.closed.contains(id)
    }

    /// Whether an order on `id` can be placed now: neither delisted nor
    /// halted. A closed market can be traded (the order waits for the open).
    pub fn tradable(&self, id: &InstrumentId) -> bool {
        !self.delisted(id) && !self.halted(id)
    }

    /// The newest known value of a market-wide series (VIX, the S&P 500,
    /// a credit spread: `MarketEvent::Indicator`), or `None` before the
    /// first. "Known" is the lookahead rule: the value arrived at the time
    /// it became public, which is after the day it describes, so its
    /// `day` is usually a day or more before [`now`](Self::now). Check
    /// that age: a source that stopped publishing leaves an old value here.
    pub fn indicator(&self, series: &SeriesId) -> Option<&IndicatorValue> {
        self.indicators
            .get(series)
            .and_then(VecDeque::back)
            .map(|v| &**v)
    }

    /// The newest known value of every series that has one, ordered by
    /// series id: what a status page shows (the engine's snapshot).
    pub fn latest_indicators(&self) -> Vec<&IndicatorValue> {
        let mut out: Vec<&IndicatorValue> = self
            .indicators
            .values()
            .filter_map(|h| h.back().map(|v| &**v))
            .collect();
        out.sort_by(|a, b| a.series.cmp(&b.series));
        out
    }

    /// Known values of a series, oldest day first, ending with
    /// [`indicator`](Self::indicator); at most `history_len` of them. A
    /// revised value replaces the one of its day in place.
    pub fn indicator_history(
        &self,
        series: &SeriesId,
    ) -> impl DoubleEndedIterator<Item = &IndicatorValue> + ExactSizeIterator {
        self.indicators
            .get(series)
            .map(VecDeque::iter)
            .unwrap_or_default()
            .map(|v| &**v)
    }

    /// Every series' values, shared (the script snapshot).
    #[cfg_attr(not(any(feature = "rhai", feature = "lua")), allow(dead_code))]
    pub(crate) fn indicators_shared(
        &self,
    ) -> &HashMap<SeriesId, VecDeque<std::sync::Arc<IndicatorValue>>> {
        &self.indicators
    }

    /// Known regulatory filings of `id`'s issuer (SEC 8-Ks:
    /// `MarketEvent::Filing`), oldest first, at most [`FILINGS_KEPT`]. Each
    /// arrived at its `known_at`, never at acceptance or before.
    pub fn filings(
        &self,
        id: &InstrumentId,
    ) -> impl DoubleEndedIterator<Item = &Filing> + ExactSizeIterator {
        self.filings
            .get(id)
            .map(VecDeque::iter)
            .unwrap_or_default()
            .map(|f| &**f)
    }

    /// Every instrument's filings, shared (the script snapshot).
    #[cfg_attr(not(any(feature = "rhai", feature = "lua")), allow(dead_code))]
    pub(crate) fn filings_shared(
        &self,
    ) -> &HashMap<InstrumentId, VecDeque<std::sync::Arc<Filing>>> {
        &self.filings
    }

    /// Every instrument's filed items, shared (the script snapshot).
    #[cfg_attr(not(any(feature = "rhai", feature = "lua")), allow(dead_code))]
    pub(crate) fn filed_shared(
        &self,
    ) -> &HashMap<InstrumentId, std::sync::Arc<HashMap<String, Timestamp>>> {
        &self.filed_items
    }

    /// The depegged assets, shared (the script snapshot).
    #[cfg_attr(not(any(feature = "rhai", feature = "lua")), allow(dead_code))]
    pub(crate) fn depegged_shared(&self) -> &std::sync::Arc<std::collections::HashSet<Asset>> {
        &self.depegged
    }

    /// When the newest known filing of `id`'s issuer reporting 8-K `item`
    /// (`bot_core::ITEM_BANKRUPTCY`) became known; `None` if none has.
    /// The engine's filing gates read this.
    pub fn filed(&self, id: &InstrumentId, item: &str) -> Option<Timestamp> {
        self.filed_items.get(id)?.get(item).copied()
    }

    /// Whether `asset`'s USD peg is broken (`MarketEvent::Depeg`): prices
    /// quoted in it move with it, not with what they price.
    pub fn depegged(&self, asset: &Asset) -> bool {
        self.depegged.contains(asset)
    }

    /// Whether `id`'s quote asset is depegged ([`depegged`](Self::depegged)).
    pub fn quote_depegged(&self, id: &InstrumentId) -> bool {
        self.instrument(id)
            .is_some_and(|i| self.depegged.contains(&i.quote))
    }

    pub fn params(&self) -> &Params {
        &self.params
    }

    /// Queues a signal for risk. Use from `on_start` and `on_fill`; signals
    /// returned from `on_event` are queued after these.
    pub fn submit(&mut self, signal: Signal) {
        self.outbox.push(signal);
    }
}

/// Engine-side operations on a [`Context`]. Not for strategies.
pub mod driver {
    use super::*;

    /// A context over `instruments` (the resolved whitelist) keeping the last
    /// `history_len` candles per instrument (at least 1).
    pub fn new(instruments: Vec<Instrument>, params: Params, history_len: usize) -> Context {
        Context {
            now: None,
            instruments: instruments.into_iter().map(|i| (i.id.clone(), i)).collect(),
            positions: HashMap::new(),
            open_orders: Vec::new(),
            cancelling: Vec::new(),
            history: HashMap::new(),
            history_len: history_len.max(1),
            rewrites: HashMap::new(),
            delisting: HashMap::new(),
            halted: std::collections::HashSet::new(),
            closed: std::collections::HashSet::new(),
            indicators: HashMap::new(),
            filings: HashMap::new(),
            filed_items: HashMap::new(),
            depegged: std::sync::Arc::default(),
            params,
            outbox: Vec::new(),
        }
    }

    pub fn set_now(ctx: &mut Context, ts: Timestamp) {
        ctx.now = Some(ts);
    }

    /// Appends a closed candle, evicting the oldest past `history_len`.
    /// Candles outside the universe are ignored.
    pub fn push_candle(ctx: &mut Context, candle: Candle) {
        if !ctx.instruments.contains_key(&candle.instrument) {
            return;
        }
        let len = ctx.history_len;
        let h = ctx.history.entry(candle.instrument.clone()).or_default();
        h.push_back(candle);
        while h.len() > len {
            h.pop_front();
        }
    }

    /// Puts `split`'s instrument's history on the post-split scale (see
    /// [`bot_core::Split::adjust`]), oldest first, so a straddling bar is
    /// judged against the rescaled close before it.
    pub fn apply_split(ctx: &mut Context, split: &bot_core::Split) {
        let Some(h) = ctx.history.get_mut(&split.instrument) else {
            return;
        };
        let mut reference = None;
        for c in h.iter_mut() {
            *c = split.adjust(c, reference);
            reference = Some(c.close);
        }
        *ctx.rewrites.entry(split.instrument.clone()).or_default() += 1;
    }

    /// Records a series value: a day already held is replaced (a source's
    /// revision), a new day goes in day order, and the oldest days past
    /// `history_len` are dropped.
    pub fn push_indicator(ctx: &mut Context, value: IndicatorValue) {
        let len = ctx.history_len;
        let h = ctx.indicators.entry(value.series.clone()).or_default();
        match h.iter().position(|v| v.day >= value.day) {
            Some(i) if h[i].day == value.day => h[i] = std::sync::Arc::new(value),
            Some(i) => h.insert(i, std::sync::Arc::new(value)),
            None => h.push_back(std::sync::Arc::new(value)),
        }
        while h.len() > len {
            h.pop_front();
        }
    }

    /// Records a filing of an instrument in the universe (others are
    /// ignored); the same accession again (a feed re-sending it) changes
    /// nothing. The oldest past [`FILINGS_KEPT`] is dropped from the list,
    /// never from [`Context::filed`].
    pub fn push_filing(ctx: &mut Context, filing: Filing) {
        if !ctx.instruments.contains_key(&filing.instrument) {
            return;
        }
        let id = filing.instrument.clone();
        let list = ctx.filings.entry(id.clone()).or_default();
        if list.iter().any(|f| f.accession == filing.accession) {
            return;
        }
        let items = std::sync::Arc::make_mut(ctx.filed_items.entry(id).or_default());
        for item in &filing.items {
            let at = items.entry(item.clone()).or_insert(filing.known_at);
            *at = (*at).max(filing.known_at);
        }
        list.push_back(std::sync::Arc::new(filing));
        while list.len() > FILINGS_KEPT {
            list.pop_front();
        }
    }

    /// Records whether `asset`'s USD peg is broken.
    pub fn set_depegged(ctx: &mut Context, asset: Asset, depegged: bool) {
        if ctx.depegged.contains(&asset) == depegged {
            return;
        }
        let set = std::sync::Arc::make_mut(&mut ctx.depegged);
        if depegged {
            set.insert(asset);
        } else {
            set.remove(&asset);
        }
    }

    /// Replaces the strategy's view of one position with the broker's.
    pub fn set_position(ctx: &mut Context, position: Position) {
        ctx.positions
            .insert(position.instrument().clone(), position);
    }

    /// Replaces the strategy's view of open orders with the broker's.
    pub fn set_open_orders(ctx: &mut Context, orders: Vec<Order>) {
        ctx.open_orders = orders;
    }

    /// Replaces the strategy's view of orders being cancelled.
    pub fn set_cancelling_orders(ctx: &mut Context, orders: Vec<Order>) {
        ctx.cancelling = orders;
    }

    /// Records a delisting schedule for `id` (`None`: withdrawn).
    pub fn set_delisting(ctx: &mut Context, id: InstrumentId, at: Option<Timestamp>) {
        match at {
            Some(at) => ctx.delisting.insert(id, at),
            None => ctx.delisting.remove(&id),
        };
    }

    /// Records whether `id` is trading (`false`: halted).
    /// Records a market session closing (`open: false`) or opening.
    pub fn set_session(ctx: &mut Context, id: InstrumentId, open: bool) {
        if open {
            ctx.closed.remove(&id);
        } else {
            ctx.closed.insert(id);
        }
    }

    pub fn set_trading(ctx: &mut Context, id: InstrumentId, trading: bool) {
        if trading {
            ctx.halted.remove(&id);
        } else {
            ctx.halted.insert(id);
        }
    }

    /// Drains queued signals in submission order.
    pub fn take_signals(ctx: &mut Context) -> Vec<Signal> {
        std::mem::take(&mut ctx.outbox)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::test_support::{btcusdt, candle};

    #[test]
    fn history_keeps_last_n_oldest_first() {
        let mut ctx = driver::new(vec![btcusdt()], Params::default(), 2);
        for i in 0..3 {
            driver::push_candle(&mut ctx, candle(i, "100"));
        }
        let id = btcusdt().id.clone();
        let opens: Vec<i64> = ctx.history(&id).map(|c| c.open_time.as_millis()).collect();
        assert_eq!(opens, vec![3_600_000, 7_200_000]);
        assert_eq!(
            ctx.last_candle(&id).unwrap().open_time.as_millis(),
            7_200_000
        );
    }

    #[test]
    fn candles_outside_universe_are_ignored() {
        let mut ctx = driver::new(vec![], Params::default(), 10);
        driver::push_candle(&mut ctx, candle(0, "100"));
        assert_eq!(ctx.history(&btcusdt().id.clone()).len(), 0);
    }

    #[test]
    fn delisting_is_known_and_passes_at_its_time() {
        let mut ctx = driver::new(vec![btcusdt()], Params::default(), 1);
        let id = btcusdt().id.clone();
        assert_eq!(ctx.delisting(&id), None);
        driver::set_delisting(&mut ctx, id.clone(), Some(Timestamp::from_millis(100)));
        driver::set_now(&mut ctx, Timestamp::from_millis(99));
        assert_eq!(ctx.delisting(&id), Some(Timestamp::from_millis(100)));
        assert!(!ctx.delisted(&id));
        driver::set_now(&mut ctx, Timestamp::from_millis(100));
        assert!(ctx.delisted(&id));
        driver::set_delisting(&mut ctx, id.clone(), None);
        assert!(!ctx.delisted(&id), "withdrawn");
    }

    #[test]
    fn a_halt_is_known_until_trading_resumes() {
        let mut ctx = driver::new(vec![btcusdt()], Params::default(), 1);
        let id = btcusdt().id.clone();
        assert!(ctx.tradable(&id) && !ctx.halted(&id));
        driver::set_trading(&mut ctx, id.clone(), false);
        assert!(ctx.halted(&id) && !ctx.tradable(&id));
        driver::set_trading(&mut ctx, id.clone(), true);
        assert!(ctx.tradable(&id));
    }

    fn value(day: i64, v: i64) -> IndicatorValue {
        IndicatorValue::new(bot_core::IndicatorSpec {
            series: "vix".parse().unwrap(),
            day: Timestamp::from_millis(day * 86_400_000),
            value: bot_core::Decimal::from(v),
            known_at: Timestamp::from_millis((day + 2) * 86_400_000),
        })
        .unwrap()
    }

    /// Days 1, 3, 2 (late), 3 revised to 33, 4 with room for 3: newest is
    /// day 4; kept days 2, 3, 4 in order, day 3 = 33.
    #[test]
    fn indicators_keep_day_order_revisions_and_a_bound() {
        let mut ctx = driver::new(vec![], Params::default(), 3);
        let vix: SeriesId = "vix".parse().unwrap();
        assert!(ctx.indicator(&vix).is_none());
        for (d, v) in [(1, 10), (3, 30), (2, 20), (3, 33), (4, 40)] {
            driver::push_indicator(&mut ctx, value(d, v));
        }
        assert_eq!(
            ctx.indicator(&vix).unwrap().value,
            bot_core::Decimal::from(40)
        );
        let kept: Vec<(i64, i64)> = ctx
            .indicator_history(&vix)
            .map(|v| {
                (
                    v.day.as_millis() / 86_400_000,
                    i64::try_from(v.value.mantissa()).unwrap(),
                )
            })
            .collect();
        assert_eq!(kept, vec![(2, 20), (3, 33), (4, 40)]);
        assert_eq!(ctx.indicator_history(&"sp500".parse().unwrap()).len(), 0);
    }

    fn filing(n: u32, items: &[&str], known: i64) -> Filing {
        Filing::new(bot_core::FilingSpec {
            instrument: btcusdt().id.clone(),
            form: "8-K".into(),
            items: items.iter().map(|s| (*s).to_owned()).collect(),
            accession: format!("0000000001-23-{n:06}"),
            accepted_at: Timestamp::from_millis(known - 1),
            known_at: Timestamp::from_millis(known),
        })
        .unwrap()
    }

    /// A bankruptcy filing stays in `filed` after 40 later filings pushed
    /// it out of the kept list; a re-sent accession is no second filing;
    /// filings of instruments outside the universe are ignored.
    #[test]
    fn filings_are_bounded_but_their_items_are_not_forgotten() {
        let mut ctx = driver::new(vec![btcusdt()], Params::default(), 5);
        let id = btcusdt().id.clone();
        driver::push_filing(&mut ctx, filing(0, &["1.03", "9.01"], 100));
        driver::push_filing(&mut ctx, filing(0, &["1.03", "9.01"], 100));
        assert_eq!(ctx.filings(&id).len(), 1);
        for n in 1..=40 {
            driver::push_filing(&mut ctx, filing(n, &["8.01"], 100 + i64::from(n)));
        }
        assert_eq!(ctx.filings(&id).len(), FILINGS_KEPT);
        assert_eq!(
            ctx.filings(&id).next().unwrap().accession,
            "0000000001-23-000009"
        );
        assert_eq!(ctx.filed(&id, "1.03"), Some(Timestamp::from_millis(100)));
        assert_eq!(ctx.filed(&id, "8.01"), Some(Timestamp::from_millis(140)));
        assert_eq!(ctx.filed(&id, "3.01"), None);

        let mut other = driver::new(vec![], Params::default(), 5);
        driver::push_filing(&mut other, filing(1, &["1.03"], 100));
        assert_eq!(other.filings(&id).len(), 0);
        assert_eq!(other.filed(&id, "1.03"), None);
    }

    #[test]
    fn a_depeg_marks_the_quote_until_it_holds_again() {
        let mut ctx = driver::new(vec![btcusdt()], Params::default(), 1);
        let id = btcusdt().id.clone();
        let usdt = Asset::new("USDT").unwrap();
        assert!(!ctx.quote_depegged(&id));
        driver::set_depegged(&mut ctx, Asset::new("USDC").unwrap(), true);
        assert!(!ctx.quote_depegged(&id), "another coin");
        driver::set_depegged(&mut ctx, usdt.clone(), true);
        assert!(ctx.quote_depegged(&id) && ctx.depegged(&usdt));
        driver::set_depegged(&mut ctx, usdt, false);
        assert!(!ctx.quote_depegged(&id));
    }

    #[test]
    fn position_defaults_to_flat() {
        let ctx = driver::new(vec![btcusdt()], Params::default(), 1);
        assert!(ctx.position(&btcusdt().id.clone()).is_flat());
    }
}
