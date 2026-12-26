use crate::{Error, IndicatorValue, InstrumentId, Notional, Price, Qty, Timestamp, VenueId};
use serde::{Deserialize, Serialize};
use std::ops::Deref;

/// Bar width. A fixed set rather than free text, so a config typo errors
/// instead of silently naming a width no venue serves. Serde names match
/// Binance (`"1m"`, `"1h"`, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Interval {
    /// One second. Binance serves it on spot (REST and WebSocket, demo and
    /// testnet included); many bars have no trades (open = close, volume 0).
    #[serde(rename = "1s")]
    S1,
    #[serde(rename = "1m")]
    M1,
    #[serde(rename = "5m")]
    M5,
    #[serde(rename = "15m")]
    M15,
    #[serde(rename = "1h")]
    H1,
    #[serde(rename = "4h")]
    H4,
    #[serde(rename = "1d")]
    D1,
}

impl Interval {
    /// Binance's code for the interval, also its serde name (`"1h"`).
    pub const fn code(self) -> &'static str {
        match self {
            Self::S1 => "1s",
            Self::M1 => "1m",
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::H1 => "1h",
            Self::H4 => "4h",
            Self::D1 => "1d",
        }
    }

    /// Bar width in milliseconds.
    pub const fn as_millis(self) -> i64 {
        const MIN: i64 = 60_000;
        match self {
            Self::S1 => 1_000,
            Self::M1 => MIN,
            Self::M5 => 5 * MIN,
            Self::M15 => 15 * MIN,
            Self::H1 => 60 * MIN,
            Self::H4 => 240 * MIN,
            Self::D1 => 1_440 * MIN,
        }
    }
}

/// Unchecked bar data. Turn it into a [`Candle`] with [`Candle::new`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandleSpec {
    pub instrument: InstrumentId,
    pub interval: Interval,
    pub open_time: Timestamp,
    /// The bar's event time; the engine orders events by it.
    pub close_time: Timestamp,
    pub open: Price,
    pub high: Price,
    pub low: Price,
    pub close: Price,
    /// Traded volume in base units.
    pub volume: Qty,
    /// Traded volume in quote units; feeds `filters.min_24h_quote_volume`.
    pub quote_volume: Notional,
}

/// One CLOSED bar.
///
/// Providers emit a candle only after `close_time` has passed, so a strategy
/// never sees a still-forming bar (invariant 2). Always internally
/// consistent: `open_time < close_time`, `0 < low <= open, close <= high`,
/// volumes non-negative.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CandleSpec", into = "CandleSpec")]
pub struct Candle(CandleSpec);

impl Candle {
    /// Validates the bar. A bad bar from a feed or cache is rejected here
    /// rather than reaching the fill model, where it would fill at a price
    /// that never traded.
    pub fn new(spec: CandleSpec) -> Result<Self, Error> {
        if spec.open_time >= spec.close_time {
            return Err(Error::InvalidCandle("open_time must precede close_time"));
        }
        if !spec.low.is_positive() {
            return Err(Error::InvalidCandle("prices must be positive"));
        }
        if spec.low > spec.open.min(spec.close) || spec.high < spec.open.max(spec.close) {
            return Err(Error::InvalidCandle(
                "open and close must lie within low..=high",
            ));
        }
        if spec.volume.is_negative() || spec.quote_volume.is_negative() {
            return Err(Error::InvalidCandle("volume must be non-negative"));
        }
        Ok(Self(spec))
    }
}

impl Deref for Candle {
    type Target = CandleSpec;
    fn deref(&self) -> &CandleSpec {
        &self.0
    }
}

impl TryFrom<CandleSpec> for Candle {
    type Error = Error;
    fn try_from(spec: CandleSpec) -> Result<Self, Error> {
        Self::new(spec)
    }
}

impl From<Candle> for CandleSpec {
    fn from(c: Candle) -> Self {
        c.0
    }
}

/// Unchecked top-of-book data. Turn it into a [`Quote`] with [`Quote::new`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteSpec {
    pub instrument: InstrumentId,
    pub ts: Timestamp,
    pub bid: Price,
    pub bid_qty: Qty,
    pub ask: Price,
    pub ask_qty: Qty,
}

/// Top of book. The type exists now; v1 never emits it. Always valid:
/// `0 < bid <= ask`, sizes non-negative.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "QuoteSpec", into = "QuoteSpec")]
pub struct Quote(QuoteSpec);

impl Quote {
    /// Rejects a crossed book (`bid > ask`), non-positive prices, and
    /// negative sizes.
    pub fn new(spec: QuoteSpec) -> Result<Self, Error> {
        if !spec.bid.is_positive() {
            return Err(Error::InvalidQuote("prices must be positive"));
        }
        if spec.bid > spec.ask {
            return Err(Error::InvalidQuote("bid must not exceed ask"));
        }
        if spec.bid_qty.is_negative() || spec.ask_qty.is_negative() {
            return Err(Error::InvalidQuote("sizes must be non-negative"));
        }
        Ok(Self(spec))
    }
}

impl Deref for Quote {
    type Target = QuoteSpec;
    fn deref(&self) -> &QuoteSpec {
        &self.0
    }
}

impl TryFrom<QuoteSpec> for Quote {
    type Error = Error;
    fn try_from(spec: QuoteSpec) -> Result<Self, Error> {
        Self::new(spec)
    }
}

impl From<Quote> for QuoteSpec {
    fn from(q: Quote) -> Self {
        q.0
    }
}

/// Corporate action. Non-exhaustive: others are additive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CorpAction {
    /// A stock split (or reverse split); see [`Split`].
    Split(Split),
    /// A cash dividend; see [`Dividend`].
    Dividend(Dividend),
}

impl CorpAction {
    /// When the action takes effect: the event's time.
    pub fn ts(&self) -> Timestamp {
        match self {
            Self::Split(s) => s.at,
            Self::Dividend(d) => d.at,
        }
    }

    /// The instrument it applies to.
    pub fn instrument(&self) -> &InstrumentId {
        match self {
            Self::Split(s) => &s.instrument,
            Self::Dividend(d) => &d.instrument,
        }
    }
}

/// Unchecked dividend data. Turn it into a [`Dividend`] with
/// [`Dividend::new`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DividendSpec {
    pub instrument: InstrumentId,
    /// Gross cash per unit held, in the instrument's quote (before any
    /// tax withheld).
    #[serde(with = "crate::instrument::decimal_str")]
    pub per_unit: rust_decimal::Decimal,
    /// Entitlement cut: whoever holds at this instant is owed it (eToro:
    /// "hold the position at the market close on the trading day before
    /// the ex-dividend date"): that close, as a split's `at`.
    pub at: Timestamp,
}

/// A cash dividend: each unit held at `at` receives `per_unit` gross; a
/// short owes it. Always valid: `per_unit` positive.
///
/// The price drops by about `per_unit` on the ex-date, so a backtest on
/// unadjusted bars (eToro's are: checked against Nasdaq's closes,
/// 2026-12-17) that ignored it would credit a short the drop and charge a
/// long it. Brokers book the cash at `at` per [`DividendTerms`]; nothing
/// else changes (no units, no orders cancelled, no history rescaled).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DividendSpec", into = "DividendSpec")]
pub struct Dividend(DividendSpec);

impl Dividend {
    /// Refuses a `per_unit` that is not positive.
    pub fn new(spec: DividendSpec) -> Result<Self, Error> {
        if spec.per_unit <= rust_decimal::Decimal::ZERO {
            return Err(Error::InvalidDividend("per_unit must be positive"));
        }
        Ok(Self(spec))
    }

    /// Cash a position of `qty` units (signed) books at `at` under
    /// `terms`: a long receives qty × per_unit × `long_paid`, a short pays
    /// |qty| × per_unit × `short_charged` (negative). Flat: zero.
    pub fn cash(&self, qty: rust_decimal::Decimal, terms: &DividendTerms) -> crate::Notional {
        let share = if qty.is_sign_negative() {
            terms.short_charged
        } else {
            terms.long_paid
        };
        crate::Notional::new(qty * self.per_unit * share)
    }
}

impl Deref for Dividend {
    type Target = DividendSpec;
    fn deref(&self) -> &DividendSpec {
        &self.0
    }
}

impl TryFrom<DividendSpec> for Dividend {
    type Error = Error;
    fn try_from(spec: DividendSpec) -> Result<Self, Error> {
        Self::new(spec)
    }
}

impl From<Dividend> for DividendSpec {
    fn from(d: Dividend) -> Self {
        d.0
    }
}

/// What share of a gross dividend a venue books: a long receives
/// `long_paid` of it (1 − the tax withheld), a short pays `short_charged`
/// of it. One value for broker and report, so backtest and live agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DividendTerms {
    pub long_paid: rust_decimal::Decimal,
    pub short_charged: rust_decimal::Decimal,
}

impl DividendTerms {
    /// Gross both ways: no tax withheld from a long, a short pays it all.
    pub const GROSS: Self = Self {
        long_paid: rust_decimal::Decimal::ONE,
        short_charged: rust_decimal::Decimal::ONE,
    };

    /// Refuses shares outside [0, 1]: no venue pays more than the dividend
    /// or charges a short more than it.
    pub fn new(
        long_paid: rust_decimal::Decimal,
        short_charged: rust_decimal::Decimal,
    ) -> Result<Self, Error> {
        let ok = |v: rust_decimal::Decimal| {
            (rust_decimal::Decimal::ZERO..=rust_decimal::Decimal::ONE).contains(&v)
        };
        if !ok(long_paid) || !ok(short_charged) {
            return Err(Error::InvalidDividend("shares must be in [0, 1]"));
        }
        Ok(Self {
            long_paid,
            short_charged,
        })
    }
}

impl Default for DividendTerms {
    fn default() -> Self {
        Self::GROSS
    }
}

/// Unchecked split data. Turn it into a [`Split`] with [`Split::new`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitSpec {
    pub instrument: InstrumentId,
    /// Units after per unit before: `10` for a 10-for-1 split, `0.1` for a
    /// 1-for-10 reverse split.
    pub ratio: rust_decimal::Decimal,
    /// When the venue switched its prices to the new scale: candles that
    /// closed before it are at the old scale. Not the exchange's ex-date
    /// as such: eToro's last bar before NVDA's 2024 split (Friday 7 June)
    /// already closed at the new scale.
    pub at: Timestamp,
}

/// A stock split: every unit held becomes `ratio` units and prices divide
/// by `ratio`, so a holding's value is unchanged. Always valid: `ratio`
/// positive and not 1.
///
/// The engine applies it at `at`: the broker multiplies the position's
/// units (cost basis and realized P&L stay: the money didn't move), working
/// orders on the instrument are cancelled (their prices are at the old
/// scale), and the strategy's history before `at` is put on the new scale
/// ([`Split::adjust`]), so indicators see no jump that never happened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SplitSpec", into = "SplitSpec")]
pub struct Split(SplitSpec);

impl Split {
    /// Refuses a ratio that is not positive, or 1 (no split).
    pub fn new(spec: SplitSpec) -> Result<Self, Error> {
        if spec.ratio <= rust_decimal::Decimal::ZERO {
            return Err(Error::InvalidSplit("ratio must be positive"));
        }
        if spec.ratio == rust_decimal::Decimal::ONE {
            return Err(Error::InvalidSplit("ratio 1 is no split"));
        }
        Ok(Self(spec))
    }

    /// Whether `p` reads as an old-scale price, judged against `reference`,
    /// a price on the new scale: further than the geometric midpoint
    /// between `reference` and `reference × ratio` from it (exact, no
    /// square root: p² against reference² × ratio). Used where a price's
    /// scale isn't known from its time: a bar straddling the split, a fill
    /// a venue made at the old scale after `at`.
    pub fn is_old_scale(&self, p: Price, reference: Price) -> bool {
        let sq = p.get() * p.get();
        let threshold = reference.get() * reference.get() * self.ratio;
        if self.ratio > rust_decimal::Decimal::ONE {
            sq > threshold
        } else {
            sq < threshold
        }
    }

    /// `c` on the post-split scale.
    ///
    /// Another instrument's candle, or one opening at or after `at`: as is.
    /// Closed before `at`: prices ÷ ratio, base volume × ratio (quote volume
    /// is money: unchanged). Straddling `at` (opened before, closed at or
    /// after): its prices may mix both scales (eToro's NVDA bar of 7 June
    /// 2024 opened at 1192 and closed at 120.6), so each price is judged on
    /// its own against `reference`, the last close on the new scale (the
    /// bar's own close without one): one further than the geometric
    /// midpoint between `reference` and `reference × ratio` from it is
    /// taken as old scale and divided. High and low are then widened to
    /// cover open and close, so the bar stays valid; the true range of a
    /// straddling bar is unknowable.
    pub fn adjust(&self, c: &Candle, reference: Option<Price>) -> Candle {
        if c.instrument != self.instrument || c.open_time >= self.at {
            return c.clone();
        }
        let r = self.ratio;
        let scale = |p: Price| Price::new(p.get() / r);
        let mut spec = c.0.clone();
        if c.close_time < self.at {
            spec.open = scale(c.open);
            spec.high = scale(c.high);
            spec.low = scale(c.low);
            spec.close = scale(c.close);
            spec.volume = Qty::new(c.volume.get() * r);
        } else {
            let reference = reference.unwrap_or(c.close);
            let fix = |p: Price| {
                if self.is_old_scale(p, reference) {
                    scale(p)
                } else {
                    p
                }
            };
            spec.open = fix(c.open);
            spec.close = fix(c.close);
            spec.high = fix(c.high).max(spec.open).max(spec.close);
            spec.low = fix(c.low).min(spec.open).min(spec.close);
            spec.high = spec.high.max(spec.low);
        }
        // Prices stayed positive and ordered: dividing by a positive ratio
        // keeps both; a straddling bar was widened to cover its own prices.
        Candle::new(spec).unwrap_or_else(|_| c.clone())
    }
}

impl Deref for Split {
    type Target = SplitSpec;
    fn deref(&self) -> &SplitSpec {
        &self.0
    }
}

impl TryFrom<SplitSpec> for Split {
    type Error = Error;
    fn try_from(spec: SplitSpec) -> Result<Self, Error> {
        Self::new(spec)
    }
}

impl From<Split> for SplitSpec {
    fn from(s: Split) -> Self {
        s.0
    }
}

/// Everything a strategy reacts to.
///
/// Backtest replays this exact stream, so backtest/live parity holds for
/// every variant, not only candles (invariant 3).
/// Non-exhaustive so strategies in other crates keep a fallback arm and
/// survive new variants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum MarketEvent {
    Candle(Candle),
    /// A closed candle delivered late, for history only: the bars a live
    /// feed fetches to warm up after a start, or to fill the gap after a
    /// reconnect (except the newest, which comes as `Candle`). The engine
    /// adds it to the strategy's history; the default `on_event` doesn't
    /// decide on it, since its next open has long passed. A backtest emits
    /// it only for its warm-up, the bars before its start: it has no
    /// outages.
    Backfill(Candle),
    Quote(Quote),
    /// Venue's trading session opened (equities). Carries its time so it
    /// orders against candles like any other event.
    SessionOpen {
        venue: VenueId,
        ts: Timestamp,
    },
    /// Venue's trading session closed (equities).
    SessionClose {
        venue: VenueId,
        ts: Timestamp,
    },
    /// A corporate action taking effect at its time (a split: see
    /// [`Split`]).
    CorporateAction(CorpAction),
    /// The venue scheduled `instrument` to stop trading at `at` (a
    /// delisting), or, with `at: None`, withdrew a schedule it had
    /// announced. `ts` is when the bot learned it. From then on the engine
    /// refuses new buys of the instrument, and from a set time before `at`
    /// it cancels the strategy's orders on it and sells the holding, so
    /// nothing is left in a coin that can no longer be sold. Strategies
    /// see the schedule through `Context::delisting`.
    Delisting {
        instrument: InstrumentId,
        at: Option<Timestamp>,
        ts: Timestamp,
    },
    /// The venue reports `instrument` trading again (`trading: true`) or
    /// halted (a suspension, a break: no orders taken, no candles), with
    /// no schedule: it may resume. While halted no order is sent on it,
    /// and strategies neither wait for its candles nor trade it; what is
    /// held stays held. `ts` is when the bot learned it.
    TradingStatus {
        instrument: InstrumentId,
        trading: bool,
        ts: Timestamp,
    },
    /// `instrument`'s market closed for the session (`open: false`: a stock
    /// overnight or at the weekend) or open again, at a venue that takes
    /// orders while closed and fills them at the open (eToro: status
    /// "WaitingForMarket", demo 2026-11-20). Unlike a halt, orders are
    /// allowed: they fill at the open, where a backtest fills them too.
    /// Strategies still decide on it and rank it, but stop waiting for its
    /// candles once they have stopped coming. `ts` is when the bot learned it.
    MarketSession {
        instrument: InstrumentId,
        open: bool,
        ts: Timestamp,
    },
    /// A perpetual's mark-price bar (the venue's index-based fair price,
    /// what liquidation is checked against), delivered just before the
    /// trade bar of the same close time. Strategies ignore it by default;
    /// the perpetual paper broker checks liquidation against its range
    /// instead of the trade bar's when it has one for that bar.
    Mark(Candle),
    /// A perpetual's funding settlement at `ts`: every open position pays
    /// `qty × mark × rate` (a positive rate: longs pay shorts), booked to
    /// realized P&L (`Position::apply_funding`). The broker settles it and
    /// the strategy sees the result in its position.
    Funding {
        instrument: InstrumentId,
        /// The funding rate for the period, as a fraction (`0.0001`).
        rate: rust_decimal::Decimal,
        /// The mark price the payment is valued at.
        mark: Price,
        ts: Timestamp,
    },
    /// A value of a market-wide series that is not an instrument (VIX, the
    /// S&P 500, a credit spread), delivered at `known_at`, when it became
    /// public, never at the day it describes (invariant 2). The engine keeps
    /// it in the strategy's `Context::indicator`; strategies that don't ask
    /// for it are unaffected. No broker settles on it.
    Indicator(IndicatorValue),
    /// A regulatory filing by `instrument`'s issuer (an SEC 8-K), delivered
    /// at its `known_at`, never at acceptance or before (invariant 2). The
    /// engine keeps it in `Context::filings`; a bankruptcy (item 1.03) or a
    /// listing notice (item 3.01) can make the engine refuse orders that
    /// open or add on the instrument (`EngineConfig::filings`). No broker
    /// settles on it.
    Filing(crate::Filing),
    /// A quote asset's peg to the US dollar broke (`depegged: true`) or
    /// held again, judged on closed bars of a USD reference market
    /// (`price` = the close that decided it). `ts` = when it became known:
    /// that bar's close. While depegged the engine refuses orders that open
    /// or add on instruments quoted in `asset` (`EngineConfig::depeg`):
    /// their prices move with the quote coin, not the base. No broker
    /// settles on it.
    Depeg {
        asset: crate::Asset,
        depegged: bool,
        price: Price,
        ts: Timestamp,
    },
    // Expiry(InstrumentId): deferred with options
}

impl MarketEvent {
    /// Event time. For a candle this is `close_time`: the moment the bar
    /// became known, never its open. The engine rejects a stream where this
    /// goes backwards.
    pub fn ts(&self) -> Timestamp {
        match self {
            Self::Candle(c) | Self::Backfill(c) | Self::Mark(c) => c.close_time,
            Self::Quote(q) => q.ts,
            Self::SessionOpen { ts, .. }
            | Self::SessionClose { ts, .. }
            | Self::Delisting { ts, .. }
            | Self::TradingStatus { ts, .. }
            | Self::MarketSession { ts, .. }
            | Self::Funding { ts, .. }
            | Self::Depeg { ts, .. } => *ts,
            Self::Indicator(v) => v.known_at,
            Self::Filing(f) => f.known_at,
            Self::CorporateAction(a) => a.ts(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn spec() -> CandleSpec {
        CandleSpec {
            instrument: "binance:BTCUSDT".parse().unwrap(),
            interval: Interval::H1,
            open_time: Timestamp::from_millis(1_704_067_200_000),
            close_time: Timestamp::from_millis(1_704_070_799_999),
            open: Price::new(dec!(100)),
            high: Price::new(dec!(110)),
            low: Price::new(dec!(95)),
            close: Price::new(dec!(105)),
            volume: Qty::new(dec!(12.5)),
            quote_volume: Notional::new(dec!(1300)),
        }
    }

    #[test]
    fn valid_candle_reads_through() {
        let c = Candle::new(spec()).unwrap();
        assert_eq!(c.close, Price::new(dec!(105)));
    }

    #[test]
    fn rejects_inconsistent_bars() {
        let cases = [
            CandleSpec {
                close_time: spec().open_time,
                ..spec()
            },
            CandleSpec {
                high: Price::new(dec!(104)),
                ..spec()
            },
            CandleSpec {
                low: Price::new(dec!(101)),
                ..spec()
            },
            CandleSpec {
                low: Price::ZERO,
                open: Price::ZERO,
                ..spec()
            },
            CandleSpec {
                volume: Qty::new(dec!(-1)),
                ..spec()
            },
        ];
        for c in cases {
            assert!(Candle::new(c).is_err());
        }
    }

    #[test]
    fn candle_event_time_is_close_time() {
        let e = MarketEvent::Candle(Candle::new(spec()).unwrap());
        assert_eq!(e.ts(), Timestamp::from_millis(1_704_070_799_999));
    }

    #[test]
    fn session_event_time() {
        let e = MarketEvent::SessionOpen {
            venue: VenueId::new("alpaca").unwrap(),
            ts: Timestamp::from_millis(42),
        };
        assert_eq!(e.ts(), Timestamp::from_millis(42));
    }

    #[test]
    fn interval_code_matches_serde_name() {
        for i in [
            Interval::M1,
            Interval::M5,
            Interval::M15,
            Interval::H1,
            Interval::H4,
            Interval::D1,
        ] {
            assert_eq!(
                serde_json::to_string(&i).unwrap(),
                format!("\"{}\"", i.code())
            );
        }
    }

    #[test]
    fn interval_widths() {
        assert_eq!(Interval::M1.as_millis(), 60_000);
        assert_eq!(Interval::H1.as_millis(), 3_600_000);
        assert_eq!(Interval::D1.as_millis(), 86_400_000);
    }

    #[test]
    fn quote_rejects_crossed_book() {
        let q = QuoteSpec {
            instrument: "binance:BTCUSDT".parse().unwrap(),
            ts: Timestamp::from_millis(0),
            bid: Price::new(dec!(101)),
            bid_qty: Qty::new(dec!(1)),
            ask: Price::new(dec!(100)),
            ask_qty: Qty::new(dec!(1)),
        };
        assert!(Quote::new(q.clone()).is_err());
        assert!(
            Quote::new(QuoteSpec {
                ask: Price::new(dec!(101)),
                ..q
            })
            .is_ok()
        );
    }

    #[test]
    fn deserializing_a_bad_candle_fails() {
        let json = serde_json::to_string(&Candle::new(spec()).unwrap()).unwrap();
        let bad = json.replace(r#""high":"110""#, r#""high":"1""#);
        assert!(serde_json::from_str::<Candle>(&bad).is_err());
    }

    #[test]
    fn one_second_interval() {
        let s1: Interval = serde_json::from_str("\"1s\"").unwrap();
        assert_eq!(s1, Interval::S1);
        assert_eq!(s1.code(), "1s");
        assert_eq!(s1.as_millis(), 1_000);
        assert_eq!(serde_json::to_string(&s1).unwrap(), "\"1s\"");
    }

    fn bar(open_ms: i64, close_ms: i64, ohlc: [&str; 4], volume: &str) -> Candle {
        let p = |s: &str| Price::new(s.parse().unwrap());
        Candle::new(CandleSpec {
            instrument: "etoro:NVDA".parse().unwrap(),
            interval: Interval::D1,
            open_time: Timestamp::from_millis(open_ms),
            close_time: Timestamp::from_millis(close_ms),
            open: p(ohlc[0]),
            high: p(ohlc[1]),
            low: p(ohlc[2]),
            close: p(ohlc[3]),
            volume: Qty::new(volume.parse().unwrap()),
            quote_volume: Notional::new(dec!(500)),
        })
        .unwrap()
    }

    fn split(ratio: rust_decimal::Decimal, at: i64) -> Split {
        Split::new(SplitSpec {
            instrument: "etoro:NVDA".parse().unwrap(),
            ratio,
            at: Timestamp::from_millis(at),
        })
        .unwrap()
    }

    /// 4-for-1 at a new-scale reference of 50: the midpoint is
    /// √(50² × 4) = 100, so 200 (old) and 51 (new) split there, and 100
    /// itself is not past it. 1-for-10 at 500: midpoint √(500² × 0.1) ≈
    /// 158.1, so 50 is old, 490 new.
    #[test]
    fn a_price_reads_old_beyond_the_geometric_midpoint() {
        let p = |v: &str| Price::new(v.parse().unwrap());
        let forward = split(rust_decimal::Decimal::new(4, 0), 0);
        assert!(forward.is_old_scale(p("200"), p("50")));
        assert!(!forward.is_old_scale(p("51"), p("50")));
        assert!(!forward.is_old_scale(p("100"), p("50")));
        let reverse = split(rust_decimal::Decimal::new(1, 1), 0);
        assert!(reverse.is_old_scale(p("50"), p("500")));
        assert!(!reverse.is_old_scale(p("490"), p("500")));
    }

    fn prices(c: &Candle) -> [Price; 4] {
        [c.open, c.high, c.low, c.close]
    }

    fn px(v: [&str; 4]) -> [Price; 4] {
        v.map(|s| Price::new(s.parse().unwrap()))
    }

    /// 0.51 gross per unit at t = 5: 10 short pay 5.10 gross, 4 long under
    /// 30% withheld receive 4 × 0.51 × 0.7 = 1.428; flat nothing; zero or
    /// negative per_unit and shares outside [0, 1] refused; the event's ts
    /// is the cut; serde keeps per_unit a string.
    #[test]
    fn a_dividend_is_paid_by_shorts_and_received_by_longs() {
        let d = Dividend::new(DividendSpec {
            instrument: "etoro:KO".parse().unwrap(),
            per_unit: dec!(0.51),
            at: Timestamp::from_millis(5),
        })
        .unwrap();
        let taxed = DividendTerms::new(dec!(0.7), dec!(1)).unwrap();
        assert_eq!(d.cash(dec!(-10), &taxed), crate::Notional::new(dec!(-5.10)));
        assert_eq!(d.cash(dec!(4), &taxed), crate::Notional::new(dec!(1.428)));
        assert_eq!(d.cash(dec!(0), &taxed), crate::Notional::ZERO);
        assert_eq!(
            d.cash(dec!(4), &DividendTerms::GROSS),
            crate::Notional::new(dec!(2.04))
        );
        for bad in [dec!(0), dec!(-0.5)] {
            let spec = DividendSpec {
                per_unit: bad,
                ..(*d).clone()
            };
            assert!(Dividend::new(spec).is_err(), "{bad}");
        }
        assert!(DividendTerms::new(dec!(1.1), dec!(1)).is_err());
        assert!(DividendTerms::new(dec!(1), dec!(-0.1)).is_err());
        let e = MarketEvent::CorporateAction(CorpAction::Dividend(d.clone()));
        assert_eq!(e.ts(), Timestamp::from_millis(5));
        let json = serde_json::to_string(&d).unwrap();
        assert!(json.contains(r#""per_unit":"0.51""#), "{json}");
        assert_eq!(serde_json::from_str::<Dividend>(&json).unwrap(), d);
    }

    #[test]
    fn a_split_needs_a_positive_ratio_other_than_one() {
        for bad in [dec!(0), dec!(-2), dec!(1)] {
            let spec = SplitSpec {
                instrument: "etoro:NVDA".parse().unwrap(),
                ratio: bad,
                at: Timestamp::from_millis(0),
            };
            assert!(Split::new(spec).is_err(), "{bad}");
        }
        assert_eq!(
            CorpAction::Split(split(dec!(10), 5)).ts(),
            Timestamp::from_millis(5)
        );
        let e = MarketEvent::CorporateAction(CorpAction::Split(split(dec!(10), 5)));
        assert_eq!(e.ts(), Timestamp::from_millis(5));
    }

    /// A bar closed before the split: prices ÷ 10, base volume × 10, the
    /// money traded (quote volume) unchanged.
    #[test]
    fn bars_before_a_split_move_to_the_new_scale() {
        let s = split(dec!(10), 1_000);
        let c = s.adjust(&bar(0, 999, ["1200", "1250", "1150", "1205"], "3"), None);
        assert_eq!(prices(&c), px(["120", "125", "115", "120.5"]));
        assert_eq!(c.volume, Qty::new(dec!(30)));
        assert_eq!(c.quote_volume, Notional::new(dec!(500)));
    }

    /// Bars opening at or after the split, and other instruments, stay.
    #[test]
    fn bars_after_a_split_and_other_coins_are_left_alone() {
        let s = split(dec!(10), 1_000);
        let after = bar(1_000, 1_999, ["120", "125", "115", "121"], "3");
        assert_eq!(s.adjust(&after, None), after);
        let mut other = CandleSpec::from(bar(0, 999, ["1200", "1250", "1150", "1205"], "3"));
        other.instrument = "etoro:AAPL".parse().unwrap();
        let other = Candle::new(other).unwrap();
        assert_eq!(s.adjust(&other, None), other);
    }

    /// eToro's NVDA bar of 7 June 2024: opened at the old scale, closed at
    /// the new. Against the previous close on the new scale (1207.9954 / 10
    /// = 120.79954, threshold √10 × that ≈ 382): open 1192.209 and high
    /// 1234.4856 are old (÷ 10), low 120 and close 120.64177 new; the low
    /// then widens to the new open.
    #[test]
    fn a_bar_straddling_the_split_has_its_old_prices_rescaled() {
        let s = split(dec!(10), 1_000);
        let c = bar(
            500,
            1_499,
            ["1192.209", "1234.4856", "120", "120.64177"],
            "3",
        );
        let c = s.adjust(&c, Some(Price::new(dec!(120.79954))));
        assert_eq!(
            prices(&c),
            px(["119.2209", "123.44856", "119.2209", "120.64177"])
        );
        // Without a reference the bar's own close decides: same answer.
        let c2 = bar(
            500,
            1_499,
            ["1192.209", "1234.4856", "120", "120.64177"],
            "3",
        );
        assert_eq!(s.adjust(&c2, None), c);
    }

    /// A 1-for-10 reverse split multiplies prices: against a new-scale
    /// close of 50 (threshold 50 × √0.1 ≈ 15.8), open 5 and low 4.9 are
    /// old (× 10), high 52 and close 51 new.
    #[test]
    fn a_reverse_split_rescales_the_other_way() {
        let s = split(dec!(0.1), 1_000);
        let old = s.adjust(&bar(0, 999, ["5", "5.2", "4.9", "5.1"], "100"), None);
        assert_eq!(prices(&old), px(["50", "52", "49", "51"]));
        assert_eq!(old.volume, Qty::new(dec!(10)));
        let straddle = bar(500, 1_499, ["5", "52", "4.9", "51"], "100");
        let c = s.adjust(&straddle, Some(Price::new(dec!(50))));
        assert_eq!(prices(&c), px(["50", "52", "49", "51"]));
    }
}
