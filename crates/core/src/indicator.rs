//! Market-wide data series that are not tradable instruments: a volatility
//! index (VIX), an index level (S&P 500), a credit spread. Strategies read
//! them as context through `MarketEvent::Indicator`; nothing trades them.
//!
//! The lookahead rule (invariant 2) is the point of this type: a value
//! describes a day (`day`), but becomes known only later (`known_at`: the
//! source publishes after the day ends, FRED the next morning). The event's
//! time is `known_at`, so a strategy sees the value only once it was
//! public. [`IndicatorValue::new`] refuses a value said to be known before
//! its day ended: no source can publish a day's close before then.

use crate::{Error, Timestamp};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::Deref;
use std::str::FromStr;

const DAY_MS: i64 = 86_400_000;

/// A series' name: lowercase letters, digits and `_`, 1–32 characters
/// (`vix`, `sp500`, `hy_oas`). Fixed case, so `VIX` in a script or config
/// is an error rather than a second series that never gets a value.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SeriesId(String);

impl SeriesId {
    pub fn new(s: impl Into<String>) -> Result<Self, Error> {
        let s = s.into();
        let ok = !s.is_empty()
            && s.len() <= 32
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if ok {
            Ok(Self(s))
        } else {
            Err(Error::InvalidId {
                kind: "series",
                value: s,
            })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SeriesId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SeriesId {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        Self::new(s)
    }
}

impl TryFrom<String> for SeriesId {
    type Error = Error;
    fn try_from(s: String) -> Result<Self, Error> {
        Self::new(s)
    }
}

impl From<SeriesId> for String {
    fn from(s: SeriesId) -> Self {
        s.0
    }
}

/// Unchecked value of a series. Turn it into an [`IndicatorValue`] with
/// [`IndicatorValue::new`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndicatorSpec {
    pub series: SeriesId,
    /// The UTC day the value describes, as its midnight (00:00 UTC).
    pub day: Timestamp,
    /// The value, in the series' own unit (VIX points, percent, an index
    /// level). Exact decimal, like everything read from a source.
    pub value: Decimal,
    /// When the value became known: the event's time.
    pub known_at: Timestamp,
}

/// One value of a market-wide series, checked: `day` is a UTC midnight and
/// `known_at` is no earlier than the end of that day.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "IndicatorSpec", into = "IndicatorSpec")]
pub struct IndicatorValue(IndicatorSpec);

impl IndicatorValue {
    pub fn new(spec: IndicatorSpec) -> Result<Self, Error> {
        if spec.day.as_millis().rem_euclid(DAY_MS) != 0 {
            return Err(Error::InvalidIndicator("day must be a UTC midnight"));
        }
        if spec.known_at.as_millis() < spec.day.as_millis() + DAY_MS {
            return Err(Error::InvalidIndicator(
                "known_at must not precede the end of the day it describes",
            ));
        }
        Ok(Self(spec))
    }
}

impl Deref for IndicatorValue {
    type Target = IndicatorSpec;
    fn deref(&self) -> &IndicatorSpec {
        &self.0
    }
}

impl TryFrom<IndicatorSpec> for IndicatorValue {
    type Error = Error;
    fn try_from(spec: IndicatorSpec) -> Result<Self, Error> {
        Self::new(spec)
    }
}

impl From<IndicatorValue> for IndicatorSpec {
    fn from(v: IndicatorValue) -> Self {
        v.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn spec(day: i64, known_at: i64) -> IndicatorSpec {
        IndicatorSpec {
            series: "vix".parse().unwrap(),
            day: Timestamp::from_millis(day),
            value: dec!(21.67),
            known_at: Timestamp::from_millis(known_at),
        }
    }

    #[test]
    fn series_names_are_lowercase_words() {
        assert_eq!(SeriesId::new("hy_oas").unwrap().as_str(), "hy_oas");
        for bad in ["", "VIX", "s&p", "a b", &"a".repeat(33)] {
            assert!(SeriesId::new(bad).is_err(), "{bad:?} accepted");
        }
    }

    /// 2026-12-04 is day 20791 (1_796_342_400_000 ms). Known at its end
    /// (00:00 next day) or later: fine. A millisecond earlier, or a day
    /// that isn't a midnight: refused.
    #[test]
    fn a_value_is_never_known_before_its_day_ends() {
        let day = 1_796_342_400_000;
        assert!(IndicatorValue::new(spec(day, day + DAY_MS)).is_ok());
        assert!(IndicatorValue::new(spec(day, day + 2 * DAY_MS)).is_ok());
        assert!(IndicatorValue::new(spec(day, day + DAY_MS - 1)).is_err());
        assert!(IndicatorValue::new(spec(day + 1, day + 3 * DAY_MS)).is_err());
    }

    #[test]
    fn serde_goes_through_the_check() {
        let day = 1_796_342_400_000;
        let ok = IndicatorValue::new(spec(day, day + DAY_MS)).unwrap();
        let json = serde_json::to_string(&ok).unwrap();
        assert_eq!(serde_json::from_str::<IndicatorValue>(&json).unwrap(), ok);
        let early = json.replace(&(day + DAY_MS).to_string(), &(day + DAY_MS - 1).to_string());
        assert!(serde_json::from_str::<IndicatorValue>(&early).is_err());
    }
}
