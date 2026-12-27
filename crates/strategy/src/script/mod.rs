//! Strategies written as scripts, loaded at startup instead of compiled in.
//!
//! A script strategy is an adapter: one Rust type that implements
//! [`Strategy`](crate::Strategy) and forwards each hook into the script. The
//! engine, risk, brokers and backtester see an ordinary strategy, so a
//! script runs unchanged in backtest and live (invariant 3) and reaches the
//! world only through a snapshot of [`Context`]
//! (invariant 5).
//!
//! This module holds what every runtime shares: where the script comes
//! from (`strategy.params.script`), what the rest of the params are, and
//! the envelope saved state travels in, the snapshot of the context a hook
//! sees (`View`) and the names scripts use for sides, kinds and time in
//! force. Each runtime ([`rhai`], [`lua`]) binds the same API to its
//! language.
//!
//! Every runtime must keep:
//! - money exact (invariant 1): no float reaches a script;
//! - no file, network, clock or randomness: a script decides from its
//!   inputs alone, the same in backtest and live;
//! - a budget per hook call, so a runaway script can't hang the bot;
//! - errors loud: a script error is a [`Strategy::fault`](crate::Strategy::fault)
//!   and stops the run, never a silently skipped decision.

#[cfg(feature = "lua")]
pub mod lua;
#[cfg(feature = "rhai")]
pub mod rhai;

use crate::{Context, StrategyError};
use bot_core::{
    Asset, Candle, Filing, IndicatorValue, Instrument, InstrumentId, Order, OrderKind, Position,
    SeriesId, Side, TimeInForce, Timestamp,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Format version of the saved-state envelope.
const ENVELOPE_VERSION: u64 = 1;

/// A loaded script: its text, and a digest so state saved by one version
/// of a script is never handed to another.
pub(crate) struct Source {
    pub path: PathBuf,
    pub text: String,
    /// Hex SHA-256 of `text`.
    pub digest: String,
}

/// Splits `strategy.params` into the script path (`script`, required) and
/// the rest, which is the script's own params.
pub(crate) fn split_params(
    name: &str,
    params: &crate::Params,
) -> Result<(PathBuf, toml::Table), StrategyError> {
    let mut table: toml::Table = params.parse(name)?;
    let bad = |reason: &str| StrategyError::Params {
        strategy: name.to_owned(),
        reason: reason.to_owned(),
    };
    match table.remove("script") {
        Some(toml::Value::String(path)) if !path.is_empty() => Ok((PathBuf::from(path), table)),
        Some(_) => Err(bad("`script` must be a non-empty path string")),
        None => Err(bad("missing `script`: the path of the script to run")),
    }
}

/// Reads the script at `path`, relative to the working directory.
pub(crate) fn load(name: &str, path: &Path) -> Result<Source, StrategyError> {
    let text = std::fs::read_to_string(path).map_err(|e| StrategyError::Params {
        strategy: name.to_owned(),
        reason: format!("can't read script {}: {e}", path.display()),
    })?;
    let digest = hex::encode(Sha256::digest(text.as_bytes()));
    Ok(Source {
        path: path.to_owned(),
        text,
        digest,
    })
}

/// Wraps a script's own state for saving, stamped with the script digest.
pub(crate) fn wrap_state(digest: &str, state: Value) -> Value {
    json!({ "v": ENVELOPE_VERSION, "script_sha256": digest, "state": state })
}

/// The script's own state from a saved envelope, if it was saved by this
/// very script (same digest) in this envelope format. State from an edited
/// script is refused: its meaning may have changed.
pub(crate) fn unwrap_state(name: &str, digest: &str, saved: Value) -> Result<Value, StrategyError> {
    let refuse = |reason: String| StrategyError::State {
        strategy: name.to_owned(),
        reason,
    };
    if saved["v"].as_u64() != Some(ENVELOPE_VERSION) {
        return Err(refuse(format!(
            "format version {:?}, expected {ENVELOPE_VERSION}",
            saved["v"].as_u64()
        )));
    }
    if saved["script_sha256"].as_str() != Some(digest) {
        return Err(refuse("saved by another version of the script".to_owned()));
    }
    let Value::Object(mut map) = saved else {
        return Err(refuse("not an object".to_owned()));
    };
    Ok(map.remove("state").unwrap_or(Value::Null))
}

/// The engine's history per instrument as shared candles, brought up to
/// date before each hook by appending only what is new, so a hook call
/// costs no copy of the whole history.
#[derive(Default)]
pub(crate) struct Mirror(
    HashMap<InstrumentId, VecDeque<Arc<Candle>>>,
    /// `Context::history_rewrites` per instrument when last synced.
    HashMap<InstrumentId, u64>,
);

impl Mirror {
    /// Brings the mirror up to `ctx`'s history: appends the candles newer
    /// than its last, drops what the engine evicted, and rebuilds it whole
    /// if the two still disagree at either end.
    pub(crate) fn sync(&mut self, ctx: &Context) {
        for inst in ctx.instruments() {
            let id = &inst.id;
            let m = self.0.entry(id.clone()).or_default();
            // Rewritten in place (a split): same ends, other prices.
            let rewrites = ctx.history_rewrites(id);
            if self.1.insert(id.clone(), rewrites).unwrap_or(0) != rewrites {
                m.clear();
            }
            let last = m.back().map(|c| c.close_time);
            let new: Vec<Arc<Candle>> = ctx
                .history(id)
                .rev()
                .take_while(|c| last.is_none_or(|t| c.close_time > t))
                .map(|c| Arc::new(c.clone()))
                .collect();
            m.extend(new.into_iter().rev());
            let len = ctx.history(id).len();
            while m.len() > len {
                m.pop_front();
            }
            let ends = |h: &VecDeque<Arc<Candle>>| {
                (
                    h.front().map(|c| c.close_time),
                    h.back().map(|c| c.close_time),
                )
            };
            let engine = (
                ctx.history(id).next().map(|c| c.close_time),
                ctx.last_candle(id).map(|c| c.close_time),
            );
            if m.len() != len || ends(m) != engine {
                *m = ctx.history(id).map(|c| Arc::new(c.clone())).collect();
            }
        }
    }

    /// `c` as the shared candle the mirror holds (a copy if it holds none).
    pub(crate) fn bar(&self, c: &Candle) -> Arc<Candle> {
        self.0
            .get(&c.instrument)
            .and_then(|m| m.back())
            .filter(|b| b.close_time == c.close_time)
            .cloned()
            .unwrap_or_else(|| Arc::new(c.clone()))
    }
}

/// What a script sees of [`Context`], built before each hook call: a
/// script holds no reference into the engine, and nothing it does to this
/// reaches the books. Candles, indicator values, filings, filed items and
/// depegged assets are shared (`Arc`), not copied.
pub(crate) struct View {
    pub(crate) now: Option<Timestamp>,
    pub(crate) instruments: Vec<Instrument>,
    pub(crate) positions: HashMap<InstrumentId, Position>,
    pub(crate) open: Vec<Order>,
    pub(crate) cancelling: Vec<Order>,
    pub(crate) history: HashMap<InstrumentId, Vec<Arc<Candle>>>,
    /// Market-wide series, oldest day first (shared with the context).
    pub(crate) indicators: HashMap<SeriesId, Vec<Arc<IndicatorValue>>>,
    /// Known filings per instrument, oldest first (shared with the context).
    pub(crate) filings: HashMap<InstrumentId, Vec<Arc<Filing>>>,
    /// Per instrument, per 8-K item: when the newest filing reporting it
    /// became known (`Context::filed`).
    pub(crate) filed: HashMap<InstrumentId, Arc<HashMap<String, Timestamp>>>,
    /// Assets whose USD peg is broken (`Context::depegged`).
    pub(crate) depegged: Arc<std::collections::HashSet<Asset>>,
}

impl View {
    pub(crate) fn new(ctx: &Context, mirror: &Mirror) -> Self {
        let instruments: Vec<Instrument> = ctx.instruments().cloned().collect();
        let mut view = View {
            now: ctx.now(),
            positions: HashMap::new(),
            open: Vec::new(),
            cancelling: Vec::new(),
            history: HashMap::new(),
            indicators: ctx
                .indicators_shared()
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect(),
            filings: ctx
                .filings_shared()
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect(),
            filed: ctx.filed_shared().clone(),
            depegged: ctx.depegged_shared().clone(),
            instruments: Vec::new(),
        };
        for i in &instruments {
            view.positions.insert(i.id.clone(), ctx.position(&i.id));
            view.open.extend(ctx.open_orders(&i.id).cloned());
            view.cancelling
                .extend(ctx.cancelling_orders(&i.id).cloned());
            let shared = mirror
                .0
                .get(&i.id)
                .map(|m| m.iter().cloned().collect())
                .unwrap_or_default();
            view.history.insert(i.id.clone(), shared);
        }
        view.instruments = instruments;
        view
    }
}

/// An instrument id as a script writes it (`"binance:btcusdt"`).
pub(crate) fn instrument_id(s: &str) -> Result<InstrumentId, String> {
    s.parse()
        .map_err(|e| format!("bad instrument id {s:?}: {e}"))
}

/// An asset code as a script writes it (`"usdt"` reads as `USDT`).
pub(crate) fn asset(s: &str) -> Result<Asset, String> {
    Asset::new(s).map_err(|e| format!("bad asset {s:?}: {e}"))
}

impl View {
    /// `Context::filed`: when the newest known filing of `id` reporting
    /// `item` became known.
    pub(crate) fn filed(&self, id: &InstrumentId, item: &str) -> Option<Timestamp> {
        self.filed.get(id)?.get(item).copied()
    }

    /// `Context::quote_depegged`: whether `id`'s quote asset is depegged.
    pub(crate) fn quote_depegged(&self, id: &InstrumentId) -> bool {
        self.instruments
            .iter()
            .find(|i| i.id == *id)
            .is_some_and(|i| self.depegged.contains(&i.quote))
    }
}

/// `"buy"` / `"sell"`.
pub(crate) fn side(s: &str) -> Result<Side, String> {
    match s {
        "buy" => Ok(Side::Buy),
        "sell" => Ok(Side::Sell),
        _ => Err(format!("side must be \"buy\" or \"sell\", got {s:?}")),
    }
}

/// The inverse of [`side`].
pub(crate) fn side_name(s: Side) -> &'static str {
    match s {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

/// `"gtc"` / `"ioc"` / `"fok"`.
pub(crate) fn tif(s: &str) -> Result<TimeInForce, String> {
    match s {
        "gtc" => Ok(TimeInForce::Gtc),
        "ioc" => Ok(TimeInForce::Ioc),
        "fok" => Ok(TimeInForce::Fok),
        _ => Err(format!("time in force must be gtc, ioc or fok, got {s:?}")),
    }
}

/// A series name (`"vix"`).
pub(crate) fn series_id(s: &str) -> Result<SeriesId, String> {
    s.parse().map_err(|e| format!("bad series name {s:?}: {e}"))
}

/// An order kind as scripts name it.
pub(crate) fn kind_name(k: &OrderKind) -> &'static str {
    match k {
        OrderKind::Market => "market",
        OrderKind::Limit { .. } => "limit",
        OrderKind::StopMarket { .. } => "stop_market",
        OrderKind::StopLimit { .. } => "stop_limit",
    }
}

/// The orders of `orders` on `id`.
pub(crate) fn orders_on<'a>(
    orders: &'a [Order],
    id: &'a InstrumentId,
) -> impl Iterator<Item = Order> + 'a {
    orders.iter().filter(move |o| o.instrument == *id).cloned()
}

/// A filing of `binance:BTCUSDT` for the runtimes' tests: accession number
/// `n`, `items`, accepted at `known - 15 min`, known at `known` ms.
#[cfg(all(test, any(feature = "rhai", feature = "lua")))]
pub(crate) fn test_filing(n: u32, items: &[&str], known: i64) -> Filing {
    Filing::new(bot_core::FilingSpec {
        instrument: crate::builtin::test_support::btcusdt().id.clone(),
        form: "8-K".to_owned(),
        items: items.iter().map(|i| (*i).to_owned()).collect(),
        accession: format!("0000000001-23-{n:06}"),
        accepted_at: Timestamp::from_millis(known - 900_000),
        known_at: Timestamp::from_millis(known),
    })
    .expect("valid test filing")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Params;

    #[test]
    fn script_path_is_split_from_the_scripts_params() {
        let p = Params::from_toml("script = \"a.rhai\"\nfee = \"0.001\"").unwrap();
        let (path, rest) = split_params("rhai", &p).unwrap();
        assert_eq!(path, PathBuf::from("a.rhai"));
        assert_eq!(rest.len(), 1);
        assert_eq!(rest["fee"].as_str(), Some("0.001"));
        for bad in ["fee = \"1\"", "script = 3", "script = \"\""] {
            let p = Params::from_toml(bad).unwrap();
            assert!(split_params("rhai", &p).is_err(), "{bad}");
        }
    }

    /// A split rewrites history in place, ends unchanged: the mirror
    /// must notice and hold the new prices, not its old copies.
    #[test]
    fn the_candle_mirror_follows_a_split() {
        use crate::builtin::test_support::{btcusdt, candle};
        use crate::driver;
        let id = btcusdt().id.clone();
        let mut ctx = driver::new(vec![btcusdt()], Params::default(), 10);
        driver::push_candle(&mut ctx, candle(0, "1000"));
        driver::push_candle(&mut ctx, candle(1, "1200"));
        let mut mirror = Mirror::default();
        mirror.sync(&ctx);
        let split = bot_core::Split::new(bot_core::SplitSpec {
            instrument: id.clone(),
            ratio: rust_decimal_macros::dec!(10),
            at: bot_core::Timestamp::from_millis(2 * 3_600_000),
        })
        .unwrap();
        driver::apply_split(&mut ctx, &split);
        mirror.sync(&ctx);
        let closes: Vec<String> = mirror.0[&id].iter().map(|c| c.close.to_string()).collect();
        assert_eq!(closes, ["100", "120"]);
        // An ordinary append afterwards still syncs incrementally.
        driver::push_candle(&mut ctx, candle(2, "121"));
        mirror.sync(&ctx);
        assert_eq!(mirror.0[&id].len(), 3);
    }

    #[test]
    fn missing_script_file_is_a_params_error() {
        let e = load("rhai", Path::new("/no/such/script.rhai"))
            .err()
            .unwrap();
        assert!(matches!(e, StrategyError::Params { .. }), "{e}");
    }

    #[test]
    fn state_round_trips_only_for_the_same_script() {
        let saved = wrap_state("abc", json!({"n": 1}));
        assert_eq!(
            unwrap_state("rhai", "abc", saved.clone()).unwrap(),
            json!({"n": 1})
        );
        assert!(unwrap_state("rhai", "def", saved).is_err());
        let other_format = json!({"v": 2, "script_sha256": "abc", "state": {}});
        assert!(unwrap_state("rhai", "abc", other_format).is_err());
    }
}
