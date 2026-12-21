//! Each symbol's fee as its venue states it, cached by `fetch-data` under
//! `fees/<venue>/<SYMBOL>.json`, so a backtest without `--fee` charges what
//! the venue charges instead of one rate for every venue. Rewritten on
//! every fetch, like the instrument's filters: a fee schedule changes.

use crate::data::{DataDir, DataError, io, write_atomic};
use bot_core::{Decimal, InstrumentId, Notional};
use exchange::paper::{FeeAsset, FeeRule, FlatFee, RateFee};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// How a venue charges one symbol's orders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum FeeKind {
    /// Fractions of the traded amount, by liquidity.
    Rate {
        #[serde(with = "bot_core::decimal_str")]
        maker: Decimal,
        #[serde(with = "bot_core::decimal_str")]
        taker: Decimal,
    },
    /// The same amount of quote on every order, whatever its size.
    PerOrder {
        #[serde(with = "bot_core::decimal_str")]
        amount: Decimal,
    },
}

/// One symbol's fee and where it was read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VenueFee {
    pub kind: FeeKind,
    /// The venue endpoint the numbers came from, shown with the backtest.
    pub source: String,
}

impl VenueFee {
    /// The paper broker's model for this fee, charged in `asset` when it is
    /// a rate (a per-order fee is always quote). `None` if a rate is outside
    /// `[0, 1)` or an amount negative.
    pub fn rule(&self, asset: FeeAsset) -> Option<FeeRule> {
        match self.kind {
            FeeKind::Rate { maker, taker } => RateFee::new(maker, taker, asset).map(FeeRule::Rate),
            FeeKind::PerOrder { amount } => FlatFee::new(Notional::new(amount)).map(FeeRule::Flat),
        }
    }

    /// One line for the backtest's notes (`0.08% maker / 0.16% taker`,
    /// `1 per order`).
    pub fn describe(&self) -> String {
        let pct = |r: Decimal| (r * Decimal::ONE_HUNDRED).normalize();
        let what = match self.kind {
            FeeKind::Rate { maker, taker } if maker == taker => format!("{}%", pct(taker)),
            FeeKind::Rate { maker, taker } => {
                format!("{}% maker / {}% taker", pct(maker), pct(taker))
            }
            FeeKind::PerOrder { amount } => format!("{} per order", amount.normalize()),
        };
        format!("{what} ({})", self.source)
    }
}

impl DataDir {
    fn fee_path(&self, id: &InstrumentId) -> PathBuf {
        self.root
            .join("fees")
            .join(id.venue().as_str())
            .join(format!("{}.json", id.symbol()))
    }

    /// `id`'s cached fee; `None` if never fetched (or the venue publishes
    /// none). Errors on a corrupt file.
    pub fn read_fee(&self, id: &InstrumentId) -> Result<Option<VenueFee>, DataError> {
        let path = self.fee_path(id);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io(&path)(e)),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| DataError::Corrupt {
                path,
                line: 1,
                reason: e.to_string(),
            })
    }

    /// Stores `fee` as `id`'s, replacing what was cached.
    pub fn write_fee(&self, id: &InstrumentId, fee: &VenueFee) -> Result<(), DataError> {
        let path = self.fee_path(id);
        let text = serde_json::to_vec_pretty(fee).map_err(|e| DataError::Corrupt {
            path: path.clone(),
            line: 0,
            reason: e.to_string(),
        })?;
        write_atomic(&path, &text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn dir(tag: &str) -> DataDir {
        let root = std::env::temp_dir().join(format!("bt-fees-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        DataDir::new(root)
    }

    #[test]
    fn round_trips_and_reads_missing_as_none() {
        let d = dir("rt");
        let id: InstrumentId = "etoro:SPY".parse().unwrap();
        assert_eq!(d.read_fee(&id).unwrap(), None);
        let fee = VenueFee {
            kind: FeeKind::PerOrder { amount: dec!(1) },
            source: "eToro what-if costs".into(),
        };
        d.write_fee(&id, &fee).unwrap();
        assert_eq!(d.read_fee(&id).unwrap(), Some(fee));
        // Money as strings on disk (invariant 1).
        let text = fs::read_to_string(d.fee_path(&id)).unwrap();
        assert!(text.contains("\"amount\": \"1\""), "{text}");
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let d = dir("bad");
        let id: InstrumentId = "max:BTCUSDT".parse().unwrap();
        let path = d.fee_path(&id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"kind":{"rate":{"maker":0.1,"taker":"0.1"}},"source":"x"}"#,
        )
        .unwrap();
        assert!(matches!(d.read_fee(&id), Err(DataError::Corrupt { .. })));
    }

    #[test]
    fn describes_rates_and_flat_fees() {
        let max = VenueFee {
            kind: FeeKind::Rate {
                maker: dec!(0.0008),
                taker: dec!(0.0016),
            },
            source: "MAX".into(),
        };
        assert_eq!(max.describe(), "0.08% maker / 0.16% taker (MAX)");
        let flat = VenueFee {
            kind: FeeKind::PerOrder { amount: dec!(1.0) },
            source: "eToro".into(),
        };
        assert_eq!(flat.describe(), "1 per order (eToro)");
        assert!(matches!(flat.rule(FeeAsset::Quote), Some(FeeRule::Flat(_))));
    }
}
