use super::Execution;
use bot_core::{Decimal, Instrument, Liquidity, Order, Price, Side, Timestamp};

/// Turns a fill model's price into the price actually paid: worse for the
/// trader by the cost of crossing the spread and moving the book.
pub trait SlippageModel: Send + Sync {
    /// `at` = when it executes (a fill: [`Execution::time`]; an estimate:
    /// the next open after the order); a model may charge more when the
    /// market is thin.
    fn apply(&self, instrument: &Instrument, side: Side, exec: Execution, at: Timestamp) -> Price;
}

/// When an order decided now fills at the earliest: the next bar's open,
/// 1 ms after the close it was decided on. Brokers price estimates
/// (reservations, expected proceeds) at it.
pub fn next_open(order: &Order) -> Timestamp {
    Timestamp::from_millis(order.created_at.as_millis() + 1)
}

/// The US stock market's sessions in New York time (daylight saving as
/// the US rule: second Sunday of March to first Sunday of November, 2:00
/// local). Holidays and early closes are not known: an approximation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsSession {
    /// Monday–Friday 9:30–16:00.
    Regular,
    /// Monday–Friday 4:00–9:30 and 16:00–20:00 (pre- and after-market).
    Extended,
    /// Everything else: 20:00–4:00 and weekends (eToro's 24/5 night
    /// session, its `.24-7` weekend prices).
    Overnight,
}

impl UsSession {
    /// The session `at` falls in.
    pub fn at(at: Timestamp) -> Self {
        let ms = at.as_millis();
        let offset_h = if us_daylight_saving(ms) { 4 } else { 5 };
        let local = ms - offset_h * 3_600_000;
        let day = local.div_euclid(86_400_000);
        let minute = local.rem_euclid(86_400_000) / 60_000;
        // 1970-01-01 was a Thursday: 0 = Sunday.
        let weekday = (day + 4).rem_euclid(7);
        if weekday == 0 || weekday == 6 {
            return Self::Overnight;
        }
        match minute {
            570..960 => Self::Regular,
            240..570 | 960..1200 => Self::Extended,
            _ => Self::Overnight,
        }
    }
}

/// Hours New York is behind UTC at `at`: 4 on daylight time, else 5 (US
/// rule as [`UsSession`]).
pub fn new_york_behind_utc_hours(at: Timestamp) -> i64 {
    if us_daylight_saving(at.as_millis()) {
        4
    } else {
        5
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The year of a day number (inverse of [`days_from_civil`], year only).
fn year_of(days: i64) -> i64 {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    yoe + era * 400 + i64::from(m <= 2)
}

/// Day number of the `n`th Sunday of month `m` in `y`.
fn nth_sunday(y: i64, m: i64, n: i64) -> i64 {
    let first = days_from_civil(y, m, 1);
    let weekday = (first + 4).rem_euclid(7);
    first + (7 - weekday) % 7 + 7 * (n - 1)
}

/// Whether New York is on daylight time at UTC millisecond `ms`: from
/// 7:00 UTC on the second Sunday of March (2:00 EST) to 6:00 UTC on the
/// first Sunday of November (2:00 EDT).
pub(crate) fn us_daylight_saving(ms: i64) -> bool {
    let year = year_of(ms.div_euclid(86_400_000));
    let start = nth_sunday(year, 3, 2) * 86_400_000 + 7 * 3_600_000;
    let end = nth_sunday(year, 11, 1) * 86_400_000 + 6 * 3_600_000;
    (start..end).contains(&ms)
}

/// Slippage in basis points on taker fills, rounded to the tick against
/// the trader (buys up, sells down), since real fills print on ticks and
/// rounding must not hand back the cost.
///
/// One rate by default. [`with_sessions`](Self::with_sessions) charges
/// other rates by US stock session ([`UsSession`]): a US stock traded at
/// night (eToro's 24/5 session) pays a spread many times its daytime one.
///
/// Maker fills get none: a limit order never fills worse than its limit,
/// so slipping it would model an impossible fill.
#[derive(Clone, Copy, Debug)]
pub struct BpsSlippage {
    rate: Decimal,
    extended: Option<Decimal>,
    overnight: Option<Decimal>,
}

fn fraction(bps: Decimal) -> Option<Decimal> {
    (bps >= Decimal::ZERO).then(|| bps / Decimal::from(10_000))
}

impl BpsSlippage {
    /// `bps` basis points (10 = 0.1%), at every hour. `None` if negative:
    /// negative slippage would be a hidden edge.
    pub fn new(bps: Decimal) -> Option<Self> {
        Some(Self {
            rate: fraction(bps)?,
            extended: None,
            overnight: None,
        })
    }

    pub fn zero() -> Self {
        Self {
            rate: Decimal::ZERO,
            extended: None,
            overnight: None,
        }
    }

    /// The same, with `extended_bps` in the US pre- and after-market and
    /// `overnight_bps` at night and on weekends ([`UsSession`]); the
    /// rate of [`new`](Self::new) stays for regular hours. A `None` keeps
    /// that rate. `None` if either is negative.
    pub fn with_sessions(
        self,
        extended_bps: Option<Decimal>,
        overnight_bps: Option<Decimal>,
    ) -> Option<Self> {
        Some(Self {
            extended: match extended_bps {
                Some(b) => Some(fraction(b)?),
                None => self.extended,
            },
            overnight: match overnight_bps {
                Some(b) => Some(fraction(b)?),
                None => self.overnight,
            },
            ..self
        })
    }

    /// The fraction charged at `at`.
    fn rate_at(&self, at: Timestamp) -> Decimal {
        if self.extended.is_none() && self.overnight.is_none() {
            return self.rate;
        }
        match UsSession::at(at) {
            UsSession::Regular => self.rate,
            UsSession::Extended => self.extended.unwrap_or(self.rate),
            UsSession::Overnight => self.overnight.unwrap_or(self.rate),
        }
    }
}

impl SlippageModel for BpsSlippage {
    fn apply(&self, instrument: &Instrument, side: Side, exec: Execution, at: Timestamp) -> Price {
        let rate = self.rate_at(at);
        if exec.liquidity == Liquidity::Maker {
            return exec.price;
        }
        // No slippage still trades on the venue's tick: history priced
        // finer than today's tick (old bars) rounds against the trader,
        // as with slippage; left raw, the fill is off tick and a
        // quote-budget buy fails the venue filters and is dropped.
        // A price too close to Decimal's limit to slip or round (no venue
        // quotes there) keeps the raw execution price rather than panic:
        // the broker's filter check then refuses what doesn't fit.
        if rate.is_zero() {
            return instrument
                .market_price(exec.price, side)
                .unwrap_or(exec.price);
        }
        let factor = match side {
            Side::Buy => Decimal::ONE + rate,
            Side::Sell => Decimal::ONE - rate,
        };
        let Some(p) = exec.price.get().checked_mul(factor).map(Price::new) else {
            return exec.price;
        };
        // round_price(.., Sell) rounds up: against a buyer; (.., Buy) down.
        let against = match side {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        };
        instrument.round_price(p, against).unwrap_or(exec.price)
    }
}

#[cfg(test)]
mod tests {

    /// 2024-03-10 is the second Sunday of March: daylight time from 7:00
    /// UTC (2:00 EST); 2024-11-03 back at 6:00 UTC (2:00 EDT).
    #[test]
    fn new_york_is_four_or_five_hours_behind() {
        let at = |ms: i64| new_york_behind_utc_hours(Timestamp::from_millis(ms));
        let mar10 = 19_792 * 86_400_000;
        assert_eq!(at(mar10 + 7 * 3_600_000 - 1), 5);
        assert_eq!(at(mar10 + 7 * 3_600_000), 4);
        let nov3 = 20_030 * 86_400_000;
        assert_eq!(at(nov3 + 6 * 3_600_000 - 1), 4);
        assert_eq!(at(nov3 + 6 * 3_600_000), 5);
    }

    use super::*;
    use crate::paper::test_support::btcusdt;
    use rust_decimal_macros::dec;

    const T0: Timestamp = Timestamp::from_millis(0);

    /// 0 bps on an open finer than the tick (1.8432, tick 0.01): a taker
    /// buy at 1.85, a sell at 1.84 (against the trader); a maker fill
    /// keeps its own price.
    #[test]
    fn zero_slippage_still_rounds_a_taker_fill_to_the_tick() {
        let i = Instrument::new(bot_core::InstrumentSpec {
            tick_size: Price::new(dec!(0.01)),
            ..(*btcusdt()).clone()
        })
        .unwrap();
        let zero = BpsSlippage::new(dec!(0)).unwrap();
        let open = exec(dec!(1.8432), Liquidity::Taker);
        assert_eq!(zero.apply(&i, Side::Buy, open, T0), Price::new(dec!(1.85)));
        assert_eq!(zero.apply(&i, Side::Sell, open, T0), Price::new(dec!(1.84)));
        let maker = exec(dec!(1.8432), Liquidity::Maker);
        assert_eq!(
            zero.apply(&i, Side::Buy, maker, T0),
            Price::new(dec!(1.8432))
        );
    }

    fn exec(price: Decimal, liquidity: Liquidity) -> Execution {
        Execution {
            price: Price::new(price),
            liquidity,
            at_open: true,
        }
    }

    #[test]
    fn ten_bps_against_the_trader_rounded_to_tick() {
        let s = BpsSlippage::new(dec!(10)).unwrap();
        let i = btcusdt();
        // 101 * 1.001 = 101.101 -> up to tick 101.11
        assert_eq!(
            s.apply(&i, Side::Buy, exec(dec!(101), Liquidity::Taker), T0),
            Price::new(dec!(101.11))
        );
        // 101 * 0.999 = 100.899 -> down to tick 100.89
        assert_eq!(
            s.apply(&i, Side::Sell, exec(dec!(101), Liquidity::Taker), T0),
            Price::new(dec!(100.89))
        );
    }

    #[test]
    fn maker_fills_are_not_slipped() {
        let s = BpsSlippage::new(dec!(10)).unwrap();
        assert_eq!(
            s.apply(&btcusdt(), Side::Buy, exec(dec!(97), Liquidity::Maker), T0),
            Price::new(dec!(97))
        );
    }

    #[test]
    fn negative_bps_rejected() {
        assert!(BpsSlippage::new(dec!(-1)).is_none());
        let s = BpsSlippage::new(dec!(1)).unwrap();
        assert!(s.with_sessions(Some(dec!(-1)), None).is_none());
        assert!(s.with_sessions(None, Some(dec!(-1))).is_none());
    }

    fn at(ms: i64) -> Timestamp {
        Timestamp::from_millis(ms)
    }

    /// UTC instants (epoch ms computed apart, by Python's datetime) and
    /// their New York session: EST in December, EDT from 2026-03-08 to
    /// 2026-11-01 (second Sunday of March, first of November).
    #[test]
    fn sessions_follow_new_york_time() {
        use UsSession::*;
        for (ms, want, what) in [
            (
                1_796_626_440_000,
                Overnight,
                "Mon 2026-12-07 06:54Z = 01:54 EST",
            ),
            (
                1_796_396_400_000,
                Regular,
                "Fri 2026-12-04 15:00Z = 10:00 EST",
            ),
            (1_796_421_600_000, Extended, "Fri 22:00Z = 17:00 EST"),
            (1_796_482_800_000, Overnight, "Sat 2026-12-05 15:00Z"),
            (
                1_796_394_600_000,
                Regular,
                "Fri 14:30Z = 9:30 EST, the open",
            ),
            (1_796_394_540_000, Extended, "Fri 14:29Z = 9:29 EST"),
            (
                1_796_418_000_000,
                Extended,
                "Fri 21:00Z = 16:00 EST, the close",
            ),
            (1_796_634_000_000, Extended, "Mon 09:00Z = 4:00 EST"),
            (1_796_633_940_000, Overnight, "Mon 08:59Z = 3:59 EST"),
            (
                1_773_063_900_000,
                Regular,
                "Mon 2026-03-09 13:45Z = 9:45 EDT",
            ),
            (
                1_772_804_700_000,
                Extended,
                "Fri 2026-03-06 13:45Z = 8:45 EST",
            ),
            (
                1_793_367_900_000,
                Regular,
                "Fri 2026-10-30 13:45Z = 9:45 EDT",
            ),
            (
                1_793_627_100_000,
                Extended,
                "Mon 2026-11-02 13:45Z = 8:45 EST",
            ),
        ] {
            assert_eq!(UsSession::at(at(ms)), want, "{what}");
        }
    }

    /// 5 bps by day, 10 pre/after-market, 20 at night: a buy at 100 on a
    /// 0.01 tick pays 100.05, 100.10, 100.20; a sell gets 99.80 at night.
    /// One rate (no sessions) charges it at every hour.
    #[test]
    fn session_rates_by_time_of_fill() {
        let s = BpsSlippage::new(dec!(5))
            .unwrap()
            .with_sessions(Some(dec!(10)), Some(dec!(20)))
            .unwrap();
        let i = btcusdt();
        let buy = |t| s.apply(&i, Side::Buy, exec(dec!(100), Liquidity::Taker), at(t));
        assert_eq!(buy(1_796_396_400_000), Price::new(dec!(100.05)));
        assert_eq!(buy(1_796_421_600_000), Price::new(dec!(100.10)));
        assert_eq!(buy(1_796_626_440_000), Price::new(dec!(100.20)));
        assert_eq!(
            s.apply(
                &i,
                Side::Sell,
                exec(dec!(100), Liquidity::Taker),
                at(1_796_626_440_000)
            ),
            Price::new(dec!(99.80))
        );
        let flat = BpsSlippage::new(dec!(5)).unwrap();
        assert_eq!(
            flat.apply(
                &i,
                Side::Buy,
                exec(dec!(100), Liquidity::Taker),
                at(1_796_626_440_000)
            ),
            Price::new(dec!(100.05))
        );
        // Only overnight set: extended hours keep the day rate.
        let night = flat.with_sessions(None, Some(dec!(20))).unwrap();
        assert_eq!(
            night.apply(
                &i,
                Side::Buy,
                exec(dec!(100), Liquidity::Taker),
                at(1_796_421_600_000)
            ),
            Price::new(dec!(100.05))
        );
    }
}
