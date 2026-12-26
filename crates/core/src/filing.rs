//! A company's filing with the US securities regulator (SEC EDGAR): an
//! 8-K "current report" says something material happened, item by item
//! (`1.03` bankruptcy or receivership, `3.01` notice of delisting or
//! failure to satisfy a listing rule, `2.02` results, …).
//!
//! The lookahead rule (invariant 2) holds as for indicators: a filing is
//! accepted by EDGAR at `accepted_at` and counts as known only at
//! `known_at` (acceptance plus the margin the source rule adds, never
//! earlier), which is the event's time. [`Filing::new`] refuses a filing
//! said to be known before it was accepted.

use crate::{Error, InstrumentId, Timestamp};
use serde::{Deserialize, Serialize};
use std::ops::Deref;

/// 8-K item 1.03: bankruptcy or receivership.
pub const ITEM_BANKRUPTCY: &str = "1.03";
/// 8-K item 3.01: notice of delisting or failure to satisfy a continued
/// listing rule or standard; transfer of listing (a voluntary move between
/// exchanges is reported under it too).
pub const ITEM_LISTING_NOTICE: &str = "3.01";

/// Unchecked filing. Turn it into a [`Filing`] with [`Filing::new`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilingSpec {
    /// The universe instrument whose issuer filed it.
    pub instrument: InstrumentId,
    /// EDGAR form type (`8-K`, `8-K/A`).
    pub form: String,
    /// The 8-K items reported (`1.03`, `9.01`), in the filer's order.
    pub items: Vec<String>,
    /// EDGAR accession number (`0001193125-23-111754`): the filing's id.
    pub accession: String,
    /// When EDGAR accepted it (UTC).
    pub accepted_at: Timestamp,
    /// When it counts as known: the event's time, never before
    /// `accepted_at`.
    pub known_at: Timestamp,
}

/// A filing, checked: form `[A-Z0-9-/]` (1–16), items `N.NN` / `NN.NN`,
/// accession `##########-##-######`, `known_at ≥ accepted_at`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "FilingSpec", into = "FilingSpec")]
pub struct Filing(FilingSpec);

fn is_item(s: &str) -> bool {
    let Some((major, minor)) = s.split_once('.') else {
        return false;
    };
    (1..=2).contains(&major.len())
        && minor.len() == 2
        && major
            .bytes()
            .chain(minor.bytes())
            .all(|b| b.is_ascii_digit())
}

fn is_accession(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 3
        && parts[0].len() == 10
        && parts[1].len() == 2
        && parts[2].len() == 6
        && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit()))
}

impl Filing {
    pub fn new(spec: FilingSpec) -> Result<Self, Error> {
        let form_ok = !spec.form.is_empty()
            && spec.form.len() <= 16
            && spec
                .form
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-' || b == b'/');
        if !form_ok {
            return Err(Error::InvalidFiling("form must be 1-16 of A-Z 0-9 - /"));
        }
        if !spec.items.iter().all(|i| is_item(i)) {
            return Err(Error::InvalidFiling("items must read N.NN"));
        }
        if !is_accession(&spec.accession) {
            return Err(Error::InvalidFiling(
                "accession must read ##########-##-######",
            ));
        }
        if spec.known_at < spec.accepted_at {
            return Err(Error::InvalidFiling(
                "known_at must not precede accepted_at",
            ));
        }
        Ok(Self(spec))
    }

    /// Whether the filing reports `item` (`"1.03"`).
    pub fn has_item(&self, item: &str) -> bool {
        self.items.iter().any(|i| i == item)
    }

    /// The same filing known at `known_at` instead (a live feed that
    /// learned it after its rule's time: never earlier than that).
    pub fn known_later(&self, known_at: Timestamp) -> Self {
        let mut spec = self.0.clone();
        spec.known_at = spec.known_at.max(known_at);
        Self(spec)
    }
}

impl Deref for Filing {
    type Target = FilingSpec;
    fn deref(&self) -> &FilingSpec {
        &self.0
    }
}

impl TryFrom<FilingSpec> for Filing {
    type Error = Error;
    fn try_from(spec: FilingSpec) -> Result<Self, Error> {
        Self::new(spec)
    }
}

impl From<Filing> for FilingSpec {
    fn from(f: Filing) -> Self {
        f.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bed Bath & Beyond's Chapter 11 8-K, as EDGAR lists it
    /// (`data.sec.gov/submissions/CIK0000886158.json`, read 2026-12-26).
    pub(crate) fn bbby() -> FilingSpec {
        FilingSpec {
            instrument: "alpaca:BBBY".parse().unwrap(),
            form: "8-K".into(),
            items: [
                "1.01", "1.03", "2.03", "2.04", "5.02", "7.01", "8.01", "9.01",
            ]
            .map(String::from)
            .to_vec(),
            accession: "0001193125-23-111754".into(),
            accepted_at: Timestamp::from_millis(1_682_336_040_000),
            known_at: Timestamp::from_millis(1_682_336_940_000),
        }
    }

    #[test]
    fn a_real_filing_reads_through_and_names_its_items() {
        let f = Filing::new(bbby()).unwrap();
        assert!(f.has_item(ITEM_BANKRUPTCY));
        assert!(!f.has_item(ITEM_LISTING_NOTICE));
        assert!(!f.has_item("1.0"));
    }

    #[test]
    fn malformed_filings_are_refused() {
        let bad = [
            FilingSpec {
                form: "8-k".into(),
                ..bbby()
            },
            FilingSpec {
                form: String::new(),
                ..bbby()
            },
            FilingSpec {
                items: vec!["1.3".into()],
                ..bbby()
            },
            FilingSpec {
                items: vec!["103".into()],
                ..bbby()
            },
            FilingSpec {
                accession: "1193125-23-111754".into(),
                ..bbby()
            },
            FilingSpec {
                known_at: Timestamp::from_millis(1_682_336_039_999),
                ..bbby()
            },
        ];
        for spec in bad {
            assert!(Filing::new(spec.clone()).is_err(), "{spec:?} accepted");
        }
        // Known at the very acceptance: allowed (the rule may add 0).
        assert!(
            Filing::new(FilingSpec {
                known_at: bbby().accepted_at,
                ..bbby()
            })
            .is_ok()
        );
    }

    #[test]
    fn known_later_only_moves_forward() {
        let f = Filing::new(bbby()).unwrap();
        let earlier = Timestamp::from_millis(0);
        assert_eq!(f.known_later(earlier).known_at, bbby().known_at);
        let later = Timestamp::from_millis(1_682_400_000_000);
        assert_eq!(f.known_later(later).known_at, later);
    }

    #[test]
    fn serde_goes_through_the_check() {
        let f = Filing::new(bbby()).unwrap();
        let json = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<Filing>(&json).unwrap(), f);
        let bad = json.replace("\"1.03\"", "\"1.3\"");
        assert!(serde_json::from_str::<Filing>(&bad).is_err());
    }
}
