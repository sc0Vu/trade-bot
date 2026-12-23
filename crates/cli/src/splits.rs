//! Which stock splits a run or backtest knows (see `config/splits/`).
//!
//! eToro's and Alpaca's lists are built into the binary, so an installed bot (whose
//! archive has no `config/`) knows the splits committed when it was built.
//! A split announced since is added through a file: `[etoro] splits_file`
//! for a run, `--splits` for a backtest, used as well as the list (the
//! same split in both counts once). Run from the source tree,
//! `config/splits/<venue>.toml` is read instead of the built-in copy, so
//! an edit there shows without a rebuild.

use anyhow::Context;
use bot_core::{Split, VenueId};
use std::path::{Path, PathBuf};

/// `config/splits/etoro.toml` as committed when this binary was built.
const ETORO: &str = include_str!("../../../config/splits/etoro.toml");
/// `config/splits/alpaca.toml` as committed when this binary was built.
const ALPACA: &str = include_str!("../../../config/splits/alpaca.toml");

/// `config/splits/<venue>.toml` under the working directory when it
/// exists, else the built-in list for `venue` (eToro's, Alpaca's; none
/// for another venue), plus
/// `extra` (an error if given and missing); duplicates dropped; oldest
/// first.
pub fn load(venue: &VenueId, extra: Option<&Path>) -> anyhow::Result<Vec<Split>> {
    let tree = PathBuf::from(format!("config/splits/{}.toml", venue.as_str()));
    let mut out = if tree.exists() {
        backtest::read_splits(&tree, venue)?
    } else if venue.as_str() == exchange::etoro::VENUE {
        backtest::parse_splits(ETORO, venue, Path::new("built-in config/splits/etoro.toml"))?
    } else if venue.as_str() == exchange::alpaca::VENUE {
        backtest::parse_splits(
            ALPACA,
            venue,
            Path::new("built-in config/splits/alpaca.toml"),
        )?
    } else {
        Vec::new()
    };
    if let Some(path) = extra {
        anyhow::ensure!(path.exists(), "no splits file at {}", path.display());
        let more = backtest::read_splits(path, venue)
            .with_context(|| format!("splits file {}", path.display()))?;
        for s in more {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out.sort_by_key(|s| s.at);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The built-in eToro list parses and is the committed file; without
    /// `config/splits/` in the working directory (tests run in
    /// crates/cli) it is what eToro gets, another venue none; an extra
    /// file adds its splits once and a missing one is an error.
    #[test]
    fn built_in_list_and_extra_file() {
        let etoro: VenueId = "etoro".parse().unwrap();
        let built_in = backtest::parse_splits(ETORO, &etoro, Path::new("built-in")).unwrap();
        let committed = backtest::read_splits(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/splits/etoro.toml"),
            &etoro,
        )
        .unwrap();
        assert_eq!(built_in, committed);
        assert_eq!(load(&etoro, None).unwrap().len(), built_in.len());
        assert!(load(&"binance".parse().unwrap(), None).unwrap().is_empty());

        let dir = std::env::temp_dir().join(format!("tb-splits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let extra = dir.join("more.toml");
        std::fs::write(
            &extra,
            "[[split]]\nsymbols = [\"NVDA\", \"KO\"]\nratio = \"10\"\nat = 2024-06-07T20:00:00Z\n\
             source = \"test\"\n",
        )
        .unwrap();
        let both = load(&etoro, Some(&extra)).unwrap();
        // NVDA's 2024 split is built in already: only KO is new.
        assert_eq!(both.len(), built_in.len() + 1);
        assert!(load(&etoro, Some(&dir.join("none.toml"))).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Alpaca's built-in list is the committed file: eToro's ten US splits,
    /// cut at the end of after-hours (20:00 New York) instead of the close,
    /// as Alpaca's raw bars include that evening's old-scale trades.
    #[test]
    fn alpacas_list_cuts_after_the_evening_session() {
        let alpaca: VenueId = "alpaca".parse().unwrap();
        let built_in = backtest::parse_splits(ALPACA, &alpaca, Path::new("built-in")).unwrap();
        let committed = backtest::read_splits(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/splits/alpaca.toml"),
            &alpaca,
        )
        .unwrap();
        assert_eq!(built_in, committed);
        assert_eq!(load(&alpaca, None).unwrap(), built_in);
        // Ten splits, Alphabet's on two symbols.
        assert_eq!(built_in.len(), 11);
        let nvda: Vec<_> = built_in
            .iter()
            .filter(|s| s.instrument.symbol().as_str() == "NVDA")
            .collect();
        // 7 June 2024, 20:00 EDT = 8 June 00:00 UTC = 1,717,804,800,000 ms.
        assert_eq!(nvda.len(), 2);
        assert_eq!(nvda[1].at.as_millis(), 1_717_804_800_000);
        // Walmart's, in winter: 23 February 2024, 20:00 EST = 24 February
        // 01:00 UTC = 1,708,736,400,000 ms.
        let wmt = built_in
            .iter()
            .find(|s| s.instrument.symbol().as_str() == "WMT")
            .unwrap();
        assert_eq!(wmt.at.as_millis(), 1_708_736_400_000);
    }
}
