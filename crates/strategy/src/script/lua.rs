//! `lua`: a strategy written as a [Lua 5.4](https://www.lua.org/manual/5.4/)
//! script, the same API as [`rhai`](super::rhai) in Lua's idiom.
//!
//! ```toml
//! [strategy]
//! name = "lua"
//! [strategy.params]
//! script = "strategies/sma_trend.lua"   # relative to the working directory
//! coin = "binance:BTCUSDT"              # the rest is the script's own params
//! ```
//!
//! # Numbers
//! Lua's numbers are 64-bit integers and binary floats; money is neither.
//! Every price, quantity and amount the host hands over is a `Decimal`
//! (a userdata with exact `+ - * / %`, unary `-`, comparisons and
//! `tostring`), and every money argument takes a `Decimal` or an integer.
//! Make one with `dec("0.001")` (or `parse_decimal`, as in Rhai) or
//! `dec(3)`; integers and decimals mix in arithmetic. Floats are kept out
//! (invariant 1): a float literal (`0.001`, `1e-3`) refuses the script at
//! build, the float functions of `math` (`sqrt`, `exp`, `pi`, ...) are
//! gone, and a float that arises anyway (`/` between two integers gives
//! one in Lua: use `//` or a decimal) fails the hook it reaches the host
//! in: as an argument, in a decimal operation, or in `state`. Decimal
//! methods: `d:round_dp(n)`, `d:floor()`, `d:ceil()`, `d:trunc()`,
//! `d:abs()`, `d:sqrt()` (`nil` for a negative), `d:to_int()` (whole
//! part, an integer), `d:is_zero()`.
//!
//! # Hooks
//! Global functions, each optional, named as in Rhai: `check_params(params)`
//! (at build; `error(..)` to refuse), `on_start(ctx)`, `on_candle(ctx,
//! candle)`, `on_fill(ctx, fill)`, `on_order(ctx, order)`,
//! `on_rejected(ctx, signal, reason)`, each returning `nil`, a signal or a
//! list of signals; `restore(saved, ctx)` on a restart: copy what you keep
//! from `saved` into `state` and return `nil`, or return a string saying
//! why it contradicts the books (the state is then dropped). Without
//! `restore` a script always starts fresh. The chunk's top level runs once
//! at build, to define them; after it the globals are read-only.
//!
//! # State
//! The global table `state`, empty at build, is the script's own state:
//! saved after every hook (live: on every event), handed back to the exact
//! script that saved it (same SHA-256). It may hold only `nil`, booleans,
//! integers, decimals, strings and tables of them (a table is a list when
//! its keys are exactly 1..n, else a map with string keys); anything else
//! stops the run, in backtest as in live. Keep nothing in upvalues
//! (`local count` above a function): it would be lost on a restart, and
//! the restart check would catch the difference.
//!
//! # ctx
//! `ctx.now` (ms, `nil` before the first event), `ctx.params` (a fresh
//! table each hook), `ctx.instruments` (ids); methods (`ctx:..`):
//! `instrument(id)` (`nil` outside the universe), `position(id)`,
//! `open_orders(id)`, `cancelling_orders(id)`, `history(id)` and
//! `history(id, n)` (closed candles, oldest first, ending at the current
//! one; prefer the newest `n`), `last_candle(id)`, `indicator(series)`,
//! `indicator_history(series, n)`, `filings(id)` (SEC 8-Ks: fields
//! `instrument form items accession accepted_at known_at`, method
//! `has_item(item)`), `filed(id, item)` (ms or `nil`), `depegged(asset)`,
//! `quote_depegged(id)`. Lists are Lua sequences (from 1). The
//! values' fields and the instrument's methods (`round_qty`,
//! `round_price`, `market_price`, `notional`, `qty_for`, `order_ok`,
//! `market_ok`) are Rhai's, called with `:` (`inst:round_qty(q)`).
//!
//! Signals: `market_buy(id, qty)`, `market_sell(id, qty)`,
//! `market_buy_quote(id, quote)`, `limit_buy(id, qty, price[, tif])`,
//! `limit_sell(..)`, `stop_buy(id, qty, stop)`, `stop_sell(..)`,
//! `stop_limit_buy(id, qty, stop, limit)`, `stop_limit_sell(..)`,
//! `market_reduce(id, side, qty)`, `cancel(order_id)`,
//! `adjust_margin(id, delta)` (isolated perp margin, + in / − out);
//! `instrument_id(s)` normalizes an id.
//!
//! # Sandbox
//! Only the `table`, `string` (without `dump`), `utf8` and integer `math`
//! libraries and the safe base functions: no `io`, `os`, `debug`,
//! `package`/`require`, `load`/`dofile`/`loadfile`, `collectgarbage`, no
//! randomness or clock. `print` goes to the log. Each hook call may run
//! [`MAX_INSTRUCTIONS`] VM instructions and the whole script hold
//! [`MEMORY_LIMIT`] bytes. Any error (an `error(..)`, a type mismatch, the
//! budget) stops the run through [`Strategy::fault`] before anything the
//! failing call returned is routed.

use super::{Mirror, Source, View, load, split_params, unwrap_state, wrap_state};
use crate::{Context, Params, Strategy, StrategyError, StrategyRegistration};
use bot_core::{
    Candle, Decimal, Fee, Filing, Fill, IndicatorValue, Instrument, Liquidity, Notional, Order,
    OrderId, OrderKind, Position, Price, Qty, Side, Signal, Size, TimeInForce, Timestamp,
};
use mlua::{
    AnyUserData, Function, HookTriggers, Lua, LuaOptions, MetaMethod, MultiValue, StdLib, Table,
    UserData, UserDataFields, UserDataMethods, Value, VmState,
};
use serde_json::Value as Json;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const NAME: &str = "lua";

/// VM instructions one hook call may run: about Rhai's budget in work, a
/// fraction of a second for a runaway loop.
pub const MAX_INSTRUCTIONS: u64 = 10_000_000;
/// Instructions between budget checks.
const CHECK_EVERY: u32 = 1_000;
/// Bytes the script's Lua state may hold.
pub const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
/// Nesting `state` may have (a cycle would otherwise recurse forever).
const MAX_DEPTH: usize = 64;
/// JSON key marking an exact decimal in saved state (as Rhai's).
const DECIMAL_TAG: &str = "$decimal";

/// A script strategy; see the module docs.
pub struct LuaStrategy {
    lua: Lua,
    source: Source,
    /// The script's own params (without `script`).
    params: toml::Table,
    /// Instructions run in the current hook call (the budget hook counts).
    used: Arc<AtomicU64>,
    /// `state` as JSON after the last hook: what `save_state` hands out.
    saved: Json,
    fault: Option<String>,
    mirror: Mirror,
}

inventory::submit! {
    StrategyRegistration { name: NAME, build: LuaStrategy::build }
}

fn err(msg: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(msg)
}

impl LuaStrategy {
    fn build(params: &Params) -> Result<Box<dyn Strategy>, StrategyError> {
        let bad = |reason: String| StrategyError::Params {
            strategy: NAME.to_owned(),
            reason,
        };
        let (path, rest) = split_params(NAME, params)?;
        let source = load(NAME, &path)?;
        let at = |e: &dyn std::fmt::Display| bad(format!("{}: {e}", path.display()));
        if let Some(lit) = float_literal(&source.text) {
            return Err(at(&format!(
                "float literal {lit:?}: write money as dec(\"{lit}\") (Lua floats are binary)"
            )));
        }
        // Refuse a float param before running anything.
        toml_check(&rest).map_err(bad)?;
        let lua = sandbox().map_err(|e| at(&e))?;
        let used = Arc::new(AtomicU64::new(0));
        let counter = used.clone();
        lua.set_hook(
            HookTriggers::new().every_nth_instruction(CHECK_EVERY),
            move |_, _| {
                let n = counter.fetch_add(u64::from(CHECK_EVERY), Ordering::Relaxed);
                if n + u64::from(CHECK_EVERY) > MAX_INSTRUCTIONS {
                    return Err(err(format!(
                        "instruction budget ({MAX_INSTRUCTIONS}) exhausted"
                    )));
                }
                Ok(VmState::Continue)
            },
        )
        .map_err(|e| at(&e))?;
        let globals = lua.globals();
        globals
            .set("state", lua.create_table().map_err(|e| at(&e))?)
            .map_err(|e| at(&e))?;
        lua.load(&source.text)
            .set_name(format!("@{}", path.display()))
            .exec()
            .map_err(|e| at(&e))?;
        // From here the globals are read-only: state lives in `state`.
        freeze_globals(&lua).map_err(|e| at(&e))?;
        let mut s = Self {
            lua,
            source,
            params: rest,
            used,
            saved: Json::Object(Default::default()),
            fault: None,
            mirror: Mirror::default(),
        };
        if let Some(f) = s.hook("check_params") {
            let p = toml_table(&s.lua, &s.params).map_err(|e| at(&e))?;
            s.used.store(0, Ordering::Relaxed);
            f.call::<MultiValue>(p).map_err(|e| at(&e))?;
            s.saved = s.state_json().map_err(|e| bad(format!("state: {e}")))?;
        }
        Ok(Box::new(s))
    }

    fn hook(&self, name: &str) -> Option<Function> {
        self.lua.globals().raw_get::<Function>(name).ok()
    }

    fn fail(&mut self, reason: String) {
        let reason = format!("script {}: {reason}", self.source.path.display());
        tracing::error!(%reason, "script strategy failed");
        self.fault = Some(reason);
    }

    fn state_json(&self) -> Result<Json, String> {
        let state: Value = self
            .lua
            .globals()
            .raw_get("state")
            .map_err(|e| e.to_string())?;
        to_json(&state, 0)
    }

    fn view(&mut self, ctx: &Context) -> mlua::Result<AnyUserData> {
        self.mirror.sync(ctx);
        let params = toml_table(&self.lua, &self.params)?;
        self.lua.create_userdata(LuaContext {
            view: Arc::new(View::new(ctx, &self.mirror)),
            params,
        })
    }

    /// Calls `name` (if defined and nothing has failed) with the context
    /// view and `args`, then saves `state`. Any error is a fault.
    fn call(
        &mut self,
        name: &str,
        ctx: &Context,
        args: impl FnOnce(&Lua) -> mlua::Result<Vec<Value>>,
    ) -> Option<Value> {
        if self.fault.is_some() {
            return None;
        }
        let f = self.hook(name)?;
        let result = (|| {
            let mut all = vec![Value::UserData(self.view(ctx)?)];
            all.extend(args(&self.lua)?);
            self.used.store(0, Ordering::Relaxed);
            f.call::<Value>(MultiValue::from_iter(all))
        })();
        match result {
            Ok(v) => match self.state_json() {
                Ok(json) => {
                    self.saved = json;
                    Some(v)
                }
                Err(e) => {
                    self.fail(format!("{name}: `state` can't be saved: {e}"));
                    None
                }
            },
            Err(e) => {
                self.fail(format!("{name}: {e}"));
                None
            }
        }
    }

    /// The signals a hook returned: `nil`, one signal, or a list of them.
    fn signals(&mut self, name: &str, returned: Option<Value>) -> Vec<Signal> {
        let Some(v) = returned else {
            return Vec::new();
        };
        let one = |v: &Value| -> Option<Signal> {
            match v {
                Value::UserData(u) => u.borrow::<LuaSignal>().ok().map(|s| s.0.clone()),
                _ => None,
            }
        };
        match &v {
            Value::Nil => Vec::new(),
            Value::UserData(_) => match one(&v) {
                Some(s) => vec![s],
                None => {
                    self.fail(format!("{name} returned a userdata that isn't a signal"));
                    Vec::new()
                }
            },
            Value::Table(t) => {
                let mut out = Vec::new();
                for item in t.clone().sequence_values::<Value>() {
                    match item.ok().as_ref().and_then(one) {
                        Some(s) => out.push(s),
                        None => {
                            self.fail(format!("{name} returned a list holding a non-signal"));
                            return Vec::new();
                        }
                    }
                }
                if out.len() != t.raw_len()
                    || t.clone().pairs::<Value, Value>().count() != out.len()
                {
                    self.fail(format!(
                        "{name} returned a table that isn't a list of signals"
                    ));
                    return Vec::new();
                }
                out
            }
            other => {
                self.fail(format!(
                    "{name} returned a {}; expected nil, a signal or a list of signals",
                    other.type_name()
                ));
                Vec::new()
            }
        }
    }

    fn submit_from(
        &mut self,
        ctx: &mut Context,
        name: &str,
        args: impl FnOnce(&Lua) -> mlua::Result<Vec<Value>>,
    ) {
        let returned = self.call(name, ctx, args);
        for s in self.signals(name, returned) {
            ctx.submit(s);
        }
    }
}

impl Strategy for LuaStrategy {
    fn name(&self) -> &str {
        NAME
    }

    fn on_start(&mut self, ctx: &mut Context) {
        self.submit_from(ctx, "on_start", |_| Ok(Vec::new()));
    }

    fn on_candle(&mut self, ctx: &mut Context, c: &Candle) -> Vec<Signal> {
        // The view syncs the mirror; the bar is taken from it after.
        let returned = {
            let mirror_bar = |m: &Mirror| m.bar(c);
            if self.fault.is_some() || self.hook("on_candle").is_none() {
                None
            } else {
                self.mirror.sync(ctx);
                let bar = mirror_bar(&self.mirror);
                self.call("on_candle", ctx, move |lua| {
                    Ok(vec![Value::UserData(lua.create_userdata(LuaCandle(bar))?)])
                })
            }
        };
        self.signals("on_candle", returned)
    }

    fn on_fill(&mut self, ctx: &mut Context, f: &Fill) {
        let f = f.clone();
        self.submit_from(ctx, "on_fill", move |lua| {
            Ok(vec![Value::UserData(lua.create_userdata(LuaFill(f))?)])
        });
    }

    fn on_order(&mut self, ctx: &mut Context, o: &Order) {
        let o = o.clone();
        self.submit_from(ctx, "on_order", move |lua| {
            Ok(vec![Value::UserData(lua.create_userdata(LuaOrder(o))?)])
        });
    }

    fn on_rejected(&mut self, ctx: &mut Context, signal: &Signal, reason: &str) {
        let (signal, reason) = (signal.clone(), reason.to_owned());
        self.submit_from(ctx, "on_rejected", move |lua| {
            Ok(vec![
                Value::UserData(lua.create_userdata(LuaSignal(signal))?),
                Value::String(lua.create_string(&reason)?),
            ])
        });
    }

    fn save_state(&self) -> Option<Json> {
        Some(wrap_state(&self.source.digest, self.saved.clone()))
    }

    fn restore_state(&mut self, state: Json, ctx: &Context) -> Result<(), StrategyError> {
        let refuse = |reason: String| StrategyError::State {
            strategy: NAME.to_owned(),
            reason,
        };
        let inner = unwrap_state(NAME, &self.source.digest, state)?;
        let Some(f) = self.hook("restore") else {
            return Err(refuse(
                "the script defines no restore(saved, ctx); starting fresh".to_owned(),
            ));
        };
        // All or nothing: the script fills a new `state`, kept only if it
        // accepts.
        let globals = self.lua.globals();
        let old: Value = globals
            .raw_get("state")
            .map_err(|e| refuse(e.to_string()))?;
        let attempt = (|| -> mlua::Result<Value> {
            let saved = from_json(&self.lua, &inner, 0)?;
            globals.raw_set("state", self.lua.create_table()?)?;
            let view = self.view(ctx)?;
            self.used.store(0, Ordering::Relaxed);
            f.call::<Value>((saved, view))
        })();
        let verdict = match attempt {
            Ok(Value::Nil) => None,
            Ok(Value::String(s)) => {
                let _ = globals.raw_set("state", old);
                return Err(refuse(s.to_string_lossy()));
            }
            Ok(v) => Some(format!(
                "restore returned a {}; expected nil or a reason string",
                v.type_name()
            )),
            Err(e) => Some(format!("restore: {e}")),
        };
        if let Some(reason) = verdict {
            let _ = globals.raw_set("state", old);
            self.fail(reason.clone());
            return Err(refuse(reason));
        }
        match self.state_json() {
            Ok(json) => {
                self.saved = json;
                Ok(())
            }
            Err(e) => {
                let _ = globals.raw_set("state", old);
                let reason = format!("restore: `state` can't be saved: {e}");
                self.fail(reason.clone());
                Err(refuse(reason))
            }
        }
    }

    fn fault(&self) -> Option<String> {
        self.fault.clone()
    }
}

// ------------------------------------------------------------ sandbox

/// A Lua state with only the libraries and functions of the module docs,
/// the memory limit and the host API.
fn sandbox() -> mlua::Result<Lua> {
    let lua = Lua::new_with(
        StdLib::TABLE | StdLib::STRING | StdLib::UTF8 | StdLib::MATH,
        LuaOptions::new(),
    )?;
    lua.set_memory_limit(MEMORY_LIMIT)?;
    let g = lua.globals();
    for name in [
        "dofile",
        "loadfile",
        "load",
        "loadstring",
        "require",
        "collectgarbage",
        "rawequal",
        "rawlen",
        "rawget",
        "rawset",
        "setmetatable",
        "getmetatable",
    ] {
        g.raw_set(name, Value::Nil)?;
    }
    let string: Table = g.get("string")?;
    string.raw_set("dump", Value::Nil)?;
    let math: Table = g.get("math")?;
    for name in [
        "random",
        "randomseed",
        "sqrt",
        "exp",
        "log",
        "sin",
        "cos",
        "tan",
        "asin",
        "acos",
        "atan",
        "pi",
        "huge",
        "modf",
        "fmod",
    ] {
        math.raw_set(name, Value::Nil)?;
    }
    g.raw_set(
        "print",
        lua.create_function(|_, args: MultiValue| {
            let text: Vec<String> = args
                .iter()
                .map(|v| v.to_string().unwrap_or_default())
                .collect();
            tracing::info!(target: "script", "{}", text.join("\t"));
            Ok(())
        })?,
    )?;
    register_api(&lua)?;
    Ok(lua)
}

/// Makes assigning a new global an error (the script's state belongs in
/// `state`, which is saved; a global isn't).
fn freeze_globals(lua: &Lua) -> mlua::Result<()> {
    let mt = lua.create_table()?;
    mt.raw_set(
        "__newindex",
        lua.create_function(|_, (_, k, _): (Value, Value, Value)| -> mlua::Result<()> {
            Err(err(format!(
                "global {:?} can't be assigned after load: keep state in `state`",
                k.to_string().unwrap_or_default()
            )))
        })?,
    )?;
    lua.globals().set_metatable(Some(mt))
}

/// The first float literal in `src`, outside strings and comments.
fn float_literal(src: &str) -> Option<String> {
    let b = src.as_bytes();
    let mut i = 0;
    let long_bracket = |i: usize| -> Option<usize> {
        // `[` `=`* `[`: the level.
        if b.get(i) != Some(&b'[') {
            return None;
        }
        let mut j = i + 1;
        while b.get(j) == Some(&b'=') {
            j += 1;
        }
        (b.get(j) == Some(&b'[')).then_some(j - i - 1)
    };
    let skip_long = |i: usize, level: usize| -> usize {
        let close = format!("]{}]", "=".repeat(level));
        src[i..]
            .find(&close)
            .map_or(b.len(), |k| i + k + close.len())
    };
    while i < b.len() {
        let c = b[i];
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            if let Some(level) = long_bracket(i + 2) {
                i = skip_long(i + 2 + level + 2, level);
            } else {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            continue;
        }
        if c == b'"' || c == b'\'' {
            i += 1;
            while i < b.len() && b[i] != c {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
            continue;
        }
        if let Some(level) = long_bracket(i) {
            i = skip_long(i + level + 2, level);
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            continue;
        }
        let starts_number = c.is_ascii_digit()
            || (c == b'.'
                && b.get(i + 1).is_some_and(u8::is_ascii_digit)
                && (i == 0 || b[i - 1] != b'.'));
        if starts_number {
            let start = i;
            let hex = c == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X'));
            let mut float = false;
            i += if hex { 2 } else { 0 };
            while i < b.len() {
                let d = b[i];
                let exp = if hex {
                    matches!(d, b'p' | b'P')
                } else {
                    matches!(d, b'e' | b'E')
                };
                if exp {
                    float = true;
                    i += 1;
                    if matches!(b.get(i), Some(b'+' | b'-')) {
                        i += 1;
                    }
                } else if d == b'.' {
                    if b.get(i + 1) == Some(&b'.') {
                        break; // `1..2` concatenation
                    }
                    float = true;
                    i += 1;
                } else if d.is_ascii_alphanumeric() || d == b'_' {
                    i += 1;
                } else {
                    break;
                }
            }
            if float {
                return Some(src[start..i].to_owned());
            }
            continue;
        }
        if c == b'.' {
            while i < b.len() && b[i] == b'.' {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    None
}

// ------------------------------------------------------------ decimal

/// An exact decimal in a script.
#[derive(Clone, Copy)]
struct Dec(Decimal);

/// A decimal from a decimal or integer value; anything else (a float
/// above all) is an error.
fn dec_of(v: &Value) -> mlua::Result<Decimal> {
    match v {
        Value::Integer(i) => Ok(Decimal::from(*i)),
        Value::UserData(u) => u
            .borrow::<Dec>()
            .map(|d| d.0)
            .map_err(|_| err("expected a decimal or an integer, got a userdata")),
        Value::Number(f) => Err(err(format!(
            "float {f} where money goes: use dec(\"..\") or integers (Lua floats are binary)"
        ))),
        other => Err(err(format!(
            "expected a decimal or an integer, got a {}",
            other.type_name()
        ))),
    }
}

fn arith(
    a: &Value,
    b: &Value,
    op: &str,
    f: impl Fn(Decimal, Decimal) -> Option<Decimal>,
) -> mlua::Result<Dec> {
    let (x, y) = (dec_of(a)?, dec_of(b)?);
    f(x, y).map(Dec).ok_or_else(|| {
        err(format!(
            "decimal {x} {op} {y}: overflow or division by zero"
        ))
    })
}

impl UserData for Dec {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_meta_function(MetaMethod::Add, |_, (a, b): (Value, Value)| {
            arith(&a, &b, "+", |x, y| x.checked_add(y))
        });
        m.add_meta_function(MetaMethod::Sub, |_, (a, b): (Value, Value)| {
            arith(&a, &b, "-", |x, y| x.checked_sub(y))
        });
        m.add_meta_function(MetaMethod::Mul, |_, (a, b): (Value, Value)| {
            arith(&a, &b, "*", |x, y| x.checked_mul(y))
        });
        m.add_meta_function(MetaMethod::Div, |_, (a, b): (Value, Value)| {
            arith(&a, &b, "/", |x, y| x.checked_div(y))
        });
        m.add_meta_function(MetaMethod::Mod, |_, (a, b): (Value, Value)| {
            arith(&a, &b, "%", |x, y| x.checked_rem(y))
        });
        m.add_meta_method(MetaMethod::Unm, |_, d, ()| Ok(Dec(-d.0)));
        m.add_meta_function(MetaMethod::Eq, |_, (a, b): (Value, Value)| {
            Ok(dec_of(&a)? == dec_of(&b)?)
        });
        m.add_meta_function(MetaMethod::Lt, |_, (a, b): (Value, Value)| {
            Ok(dec_of(&a)? < dec_of(&b)?)
        });
        m.add_meta_function(MetaMethod::Le, |_, (a, b): (Value, Value)| {
            Ok(dec_of(&a)? <= dec_of(&b)?)
        });
        m.add_meta_method(MetaMethod::ToString, |_, d, ()| Ok(d.0.to_string()));
        m.add_meta_function(MetaMethod::Concat, |_, (a, b): (Value, Value)| {
            let s = |v: &Value| -> mlua::Result<String> {
                match v {
                    Value::UserData(u) => Ok(u.borrow::<Dec>()?.0.to_string()),
                    Value::String(s) => Ok(s.to_str()?.to_string()),
                    Value::Integer(i) => Ok(i.to_string()),
                    other => Err(err(format!("can't concatenate a {}", other.type_name()))),
                }
            };
            Ok(format!("{}{}", s(&a)?, s(&b)?))
        });
        m.add_method("round_dp", |_, d, n: u32| Ok(Dec(d.0.round_dp(n))));
        m.add_method("floor", |_, d, ()| Ok(Dec(d.0.floor())));
        m.add_method("ceil", |_, d, ()| Ok(Dec(d.0.ceil())));
        m.add_method("trunc", |_, d, ()| Ok(Dec(d.0.trunc())));
        m.add_method("abs", |_, d, ()| Ok(Dec(d.0.abs())));
        m.add_method("is_zero", |_, d, ()| Ok(d.0.is_zero()));
        m.add_method("sqrt", |_, d, ()| {
            use rust_decimal::MathematicalOps;
            Ok(d.0.sqrt().map(Dec))
        });
        m.add_method("to_int", |_, d, ()| {
            use rust_decimal::prelude::ToPrimitive;
            d.0.trunc()
                .to_i64()
                .ok_or_else(|| err(format!("{} doesn't fit an integer", d.0)))
        });
    }
}

/// `dec(x)` / `parse_decimal(x)`: from a string (`"0.001"`), an integer or
/// a decimal.
fn make_dec(v: Value) -> mlua::Result<Dec> {
    match &v {
        Value::String(s) => {
            let s = s.to_str()?;
            Decimal::from_str_exact(s.trim())
                .map(Dec)
                .map_err(|e| err(format!("dec({s:?}): {e}")))
        }
        _ => dec_of(&v).map(Dec),
    }
}

fn opt_dec(d: Option<Decimal>) -> Option<Dec> {
    d.map(Dec)
}

// ------------------------------------------------------------ values

fn ms(t: Timestamp) -> i64 {
    t.as_millis()
}

fn id_of(s: &str) -> mlua::Result<bot_core::InstrumentId> {
    super::instrument_id(s).map_err(err)
}

fn side_of(s: &str) -> mlua::Result<Side> {
    super::side(s).map_err(err)
}

struct LuaCandle(Arc<Candle>);

impl UserData for LuaCandle {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("instrument", |_, c| Ok(c.0.instrument.to_string()));
        f.add_field_method_get("open_time", |_, c| Ok(ms(c.0.open_time)));
        f.add_field_method_get("close_time", |_, c| Ok(ms(c.0.close_time)));
        f.add_field_method_get("open", |_, c| Ok(Dec(c.0.open.get())));
        f.add_field_method_get("high", |_, c| Ok(Dec(c.0.high.get())));
        f.add_field_method_get("low", |_, c| Ok(Dec(c.0.low.get())));
        f.add_field_method_get("close", |_, c| Ok(Dec(c.0.close.get())));
        f.add_field_method_get("volume", |_, c| Ok(Dec(c.0.volume.get())));
        f.add_field_method_get("quote_volume", |_, c| Ok(Dec(c.0.quote_volume.get())));
    }
}

struct LuaIndicator(Arc<IndicatorValue>);

impl UserData for LuaIndicator {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("series", |_, v| Ok(v.0.series.to_string()));
        f.add_field_method_get("day", |_, v| Ok(ms(v.0.day)));
        f.add_field_method_get("value", |_, v| Ok(Dec(v.0.value)));
        f.add_field_method_get("known_at", |_, v| Ok(ms(v.0.known_at)));
    }
}

struct LuaFiling(Arc<Filing>);

impl UserData for LuaFiling {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("instrument", |_, v| Ok(v.0.instrument.to_string()));
        f.add_field_method_get("form", |_, v| Ok(v.0.form.clone()));
        f.add_field_method_get("items", |lua, v| {
            lua.create_sequence_from(v.0.items.iter().cloned())
        });
        f.add_field_method_get("accession", |_, v| Ok(v.0.accession.clone()));
        f.add_field_method_get("accepted_at", |_, v| Ok(ms(v.0.accepted_at)));
        f.add_field_method_get("known_at", |_, v| Ok(ms(v.0.known_at)));
    }

    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("has_item", |_, v, item: String| Ok(v.0.has_item(&item)));
    }
}

struct LuaPosition(Position);

impl UserData for LuaPosition {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("instrument", |_, p| Ok(p.0.instrument().to_string()));
        f.add_field_method_get("qty", |_, p| Ok(Dec(p.0.qty().get())));
        f.add_field_method_get("cost_basis", |_, p| Ok(Dec(p.0.cost_basis().get())));
        f.add_field_method_get("realized_pnl", |_, p| Ok(Dec(p.0.realized_pnl().get())));
        f.add_field_method_get("is_flat", |_, p| Ok(p.0.is_flat()));
    }
}

struct LuaInstrument(Instrument);

impl UserData for LuaInstrument {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("id", |_, i| Ok(i.0.id.to_string()));
        f.add_field_method_get("base", |_, i| Ok(i.0.base.to_string()));
        f.add_field_method_get("quote", |_, i| Ok(i.0.quote.to_string()));
        f.add_field_method_get("tick_size", |_, i| Ok(Dec(i.0.tick_size.get())));
        f.add_field_method_get("lot_size", |_, i| Ok(Dec(i.0.lot_size.get())));
        f.add_field_method_get("min_qty", |_, i| Ok(Dec(i.0.min_qty.get())));
        f.add_field_method_get("min_notional", |_, i| Ok(Dec(i.0.min_notional.get())));
    }

    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("round_qty", |_, i, q: Value| {
            Ok(Dec(i.0.round_qty(Qty::new(dec_of(&q)?)).get()))
        });
        m.add_method("round_price", |_, i, (p, s): (Value, String)| {
            Ok(Dec(i
                .0
                .round_price(Price::new(dec_of(&p)?), side_of(&s)?)
                .map_err(err)?
                .get()))
        });
        m.add_method("market_price", |_, i, (r, s): (Value, String)| {
            Ok(Dec(i
                .0
                .market_price(Price::new(dec_of(&r)?), side_of(&s)?)
                .map_err(err)?
                .get()))
        });
        m.add_method("notional", |_, i, (q, p): (Value, Value)| {
            Ok(Dec(i
                .0
                .checked_notional(Qty::new(dec_of(&q)?), Price::new(dec_of(&p)?))
                .map_err(err)?
                .get()))
        });
        m.add_method("qty_for", |_, i, (n, p): (Value, Value)| {
            Ok(opt_dec(
                i.0.qty_for(Notional::new(dec_of(&n)?), Price::new(dec_of(&p)?))
                    .ok()
                    .map(Qty::get),
            ))
        });
        m.add_method("order_ok", |_, i, (q, p): (Value, Value)| {
            Ok(i.0
                .check_order(Qty::new(dec_of(&q)?), Price::new(dec_of(&p)?))
                .is_ok())
        });
        m.add_method("market_ok", |_, i, (q, r, s): (Value, Value, String)| {
            Ok(i.0
                .check_market(Qty::new(dec_of(&q)?), Price::new(dec_of(&r)?), side_of(&s)?)
                .is_ok())
        });
    }
}

struct LuaOrder(Order);

impl UserData for LuaOrder {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("id", |_, o| Ok(o.0.id.to_string()));
        f.add_field_method_get("instrument", |_, o| Ok(o.0.instrument.to_string()));
        f.add_field_method_get("side", |_, o| Ok(super::side_name(o.0.side)));
        f.add_field_method_get("kind", |_, o| Ok(super::kind_name(&o.0.kind)));
        f.add_field_method_get("qty", |_, o| {
            Ok(match o.0.size {
                Size::Base(q) => Some(Dec(q.get())),
                Size::Quote(_) => None,
            })
        });
        f.add_field_method_get("quote", |_, o| {
            Ok(match o.0.size {
                Size::Quote(n) => Some(Dec(n.get())),
                Size::Base(_) => None,
            })
        });
        f.add_field_method_get("price", |_, o| {
            Ok(match o.0.kind {
                OrderKind::Limit { price, .. } => Some(Dec(price.get())),
                OrderKind::StopLimit { limit, .. } => Some(Dec(limit.get())),
                _ => None,
            })
        });
        f.add_field_method_get("stop", |_, o| {
            Ok(match o.0.kind {
                OrderKind::StopMarket { stop } | OrderKind::StopLimit { stop, .. } => {
                    Some(Dec(stop.get()))
                }
                _ => None,
            })
        });
        f.add_field_method_get("created_at", |_, o| Ok(ms(o.0.created_at)));
    }
}

struct LuaFill(Fill);

impl UserData for LuaFill {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("order_id", |_, x| Ok(x.0.order_id.to_string()));
        f.add_field_method_get("instrument", |_, x| Ok(x.0.instrument.to_string()));
        f.add_field_method_get("side", |_, x| Ok(super::side_name(x.0.side)));
        f.add_field_method_get("qty", |_, x| Ok(Dec(x.0.qty.get())));
        f.add_field_method_get("price", |_, x| Ok(Dec(x.0.price.get())));
        f.add_field_method_get("liquidity", |_, x| {
            Ok(match x.0.liquidity {
                Liquidity::Maker => "maker",
                Liquidity::Taker => "taker",
            })
        });
        f.add_field_method_get("ts", |_, x| Ok(ms(x.0.ts)));
        f.add_field_method_get("fee_kind", |_, x| {
            Ok(match x.0.fee {
                Fee::Base(_) => "base",
                Fee::Quote(_) => "quote",
                Fee::Other { .. } => "other",
            })
        });
        f.add_field_method_get("fee_amount", |_, x| {
            Ok(Dec(match &x.0.fee {
                Fee::Base(q) => q.get(),
                Fee::Quote(n) => n.get(),
                Fee::Other { amount, .. } => amount.get(),
            }))
        });
        f.add_field_method_get("fee_asset", |_, x| {
            Ok(match &x.0.fee {
                Fee::Other { asset, .. } => Some(asset.to_string()),
                _ => None,
            })
        });
        f.add_field_method_get("fee_value", |_, x| {
            Ok(match &x.0.fee {
                Fee::Quote(n) => Some(Dec(n.get())),
                Fee::Other { value, .. } => opt_dec(value.map(Notional::get)),
                Fee::Base(_) => None,
            })
        });
    }
}

struct LuaSignal(Signal);

impl UserData for LuaSignal {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("action", |_, s| {
            Ok(match s.0 {
                Signal::Submit { .. } => "submit",
                Signal::Reduce { .. } => "reduce",
                Signal::Cancel(_) => "cancel",
                Signal::AdjustMargin { .. } => "adjust_margin",
                Signal::Transfer { .. } => "transfer",
            })
        });
        f.add_field_method_get("instrument", |_, s| {
            Ok(match &s.0 {
                Signal::Submit { instrument, .. }
                | Signal::Reduce { instrument, .. }
                | Signal::AdjustMargin { instrument, .. } => Some(instrument.to_string()),
                Signal::Cancel(_) | Signal::Transfer { .. } => None,
            })
        });
        f.add_field_method_get("side", |_, s| {
            Ok(match &s.0 {
                Signal::Submit { side, .. } | Signal::Reduce { side, .. } => {
                    Some(super::side_name(*side))
                }
                Signal::Cancel(_) | Signal::AdjustMargin { .. } | Signal::Transfer { .. } => None,
            })
        });
        f.add_field_method_get("order_id", |_, s| {
            Ok(match &s.0 {
                Signal::Cancel(id) => Some(id.to_string()),
                _ => None,
            })
        });
    }
}

// ---------------------------------------------------------------- ctx

/// What a script sees of [`Context`] (the shared `View`) and a fresh copy of its
/// params.
struct LuaContext {
    view: Arc<View>,
    params: Table,
}

fn list<T: UserData + mlua::MaybeSend + mlua::MaybeSync + 'static>(
    lua: &Lua,
    items: impl Iterator<Item = T>,
) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    for (i, x) in items.enumerate() {
        t.raw_seti(i + 1, lua.create_userdata(x)?)?;
    }
    Ok(t)
}

fn count(n: i64, what: &str) -> mlua::Result<usize> {
    usize::try_from(n).map_err(|_| err(format!("{what}: n must be >= 0, got {n}")))
}

impl UserData for LuaContext {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("now", |_, c| Ok(c.view.now.map(ms)));
        f.add_field_method_get("params", |_, c| Ok(c.params.clone()));
        f.add_field_method_get("instruments", |lua, c| {
            lua.create_sequence_from(c.view.instruments.iter().map(|i| i.id.to_string()))
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("instrument", |_, c, id: String| {
            let id = id_of(&id)?;
            Ok(c.view
                .instruments
                .iter()
                .find(|i| i.id == id)
                .map(|i| LuaInstrument(i.clone())))
        });
        m.add_method("position", |_, c, id: String| {
            let id = id_of(&id)?;
            Ok(LuaPosition(
                c.view
                    .positions
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| Position::flat(id)),
            ))
        });
        m.add_method("open_orders", |lua, c, id: String| {
            let id = id_of(&id)?;
            list(lua, super::orders_on(&c.view.open, &id).map(LuaOrder))
        });
        m.add_method("cancelling_orders", |lua, c, id: String| {
            let id = id_of(&id)?;
            list(lua, super::orders_on(&c.view.cancelling, &id).map(LuaOrder))
        });
        m.add_method("history", |lua, c, (id, n): (String, Option<i64>)| {
            let id = id_of(&id)?;
            let h = c.view.history.get(&id).map(Vec::as_slice).unwrap_or(&[]);
            let n = match n {
                Some(n) => count(n, "history(id, n)")?,
                None => h.len(),
            };
            list(
                lua,
                h[h.len().saturating_sub(n)..]
                    .iter()
                    .cloned()
                    .map(LuaCandle),
            )
        });
        m.add_method("last_candle", |_, c, id: String| {
            let id = id_of(&id)?;
            Ok(c.view
                .history
                .get(&id)
                .and_then(|h| h.last())
                .map(|b| LuaCandle(b.clone())))
        });
        m.add_method("indicator", |_, c, s: String| {
            let s = super::series_id(&s).map_err(err)?;
            Ok(c.view
                .indicators
                .get(&s)
                .and_then(|h| h.last())
                .map(|v| LuaIndicator(v.clone())))
        });
        m.add_method("indicator_history", |lua, c, (s, n): (String, i64)| {
            let s = super::series_id(&s).map_err(err)?;
            let n = count(n, "indicator_history(series, n)")?;
            let h = c.view.indicators.get(&s).map(Vec::as_slice).unwrap_or(&[]);
            list(
                lua,
                h[h.len().saturating_sub(n)..]
                    .iter()
                    .cloned()
                    .map(LuaIndicator),
            )
        });
        m.add_method("filings", |lua, c, id: String| {
            let id = id_of(&id)?;
            let h = c.view.filings.get(&id).map(Vec::as_slice).unwrap_or(&[]);
            list(lua, h.iter().cloned().map(LuaFiling))
        });
        m.add_method("filed", |_, c, (id, item): (String, String)| {
            Ok(c.view.filed(&id_of(&id)?, &item).map(ms))
        });
        m.add_method("depegged", |_, c, a: String| {
            Ok(c.view.depegged.contains(&super::asset(&a).map_err(err)?))
        });
        m.add_method("quote_depegged", |_, c, id: String| {
            Ok(c.view.quote_depegged(&id_of(&id)?))
        });
    }
}

// ------------------------------------------------------------ signals

fn submit(id: &str, side: Side, size: Size, kind: OrderKind) -> mlua::Result<LuaSignal> {
    Ok(LuaSignal(Signal::Submit {
        instrument: id_of(id)?,
        side,
        size,
        kind,
    }))
}

fn base(q: &Value) -> mlua::Result<Size> {
    Ok(Size::Base(Qty::new(dec_of(q)?)))
}

fn price(p: &Value) -> mlua::Result<Price> {
    Ok(Price::new(dec_of(p)?))
}

fn register_api(lua: &Lua) -> mlua::Result<()> {
    let g = lua.globals();
    g.raw_set("dec", lua.create_function(|_, v: Value| make_dec(v))?)?;
    g.raw_set(
        "parse_decimal",
        lua.create_function(|_, v: Value| make_dec(v))?,
    )?;
    g.raw_set(
        "instrument_id",
        lua.create_function(|_, s: String| Ok(id_of(&s)?.to_string()))?,
    )?;
    g.raw_set(
        "cancel",
        lua.create_function(|_, s: String| {
            OrderId::new(&s)
                .map(|id| LuaSignal(Signal::Cancel(id)))
                .map_err(|e| err(format!("bad order id {s:?}: {e}")))
        })?,
    )?;
    g.raw_set(
        "market_reduce",
        lua.create_function(|_, (id, s, q): (String, String, Value)| {
            Ok(LuaSignal(Signal::Reduce {
                instrument: id_of(&id)?,
                side: side_of(&s)?,
                qty: Qty::new(dec_of(&q)?),
                kind: OrderKind::Market,
            }))
        })?,
    )?;
    g.raw_set(
        "adjust_margin",
        lua.create_function(|_, (id, d): (String, Value)| {
            Ok(LuaSignal(Signal::AdjustMargin {
                instrument: id_of(&id)?,
                delta: Notional::new(dec_of(&d)?),
            }))
        })?,
    )?;
    for (name, side) in [("market_buy", Side::Buy), ("market_sell", Side::Sell)] {
        g.raw_set(
            name,
            lua.create_function(move |_, (id, q): (String, Value)| {
                submit(&id, side, base(&q)?, OrderKind::Market)
            })?,
        )?;
    }
    g.raw_set(
        "market_buy_quote",
        lua.create_function(|_, (id, n): (String, Value)| {
            submit(
                &id,
                Side::Buy,
                Size::Quote(Notional::new(dec_of(&n)?)),
                OrderKind::Market,
            )
        })?,
    )?;
    for (name, side) in [("limit_buy", Side::Buy), ("limit_sell", Side::Sell)] {
        g.raw_set(
            name,
            lua.create_function(
                move |_, (id, q, p, t): (String, Value, Value, Option<String>)| {
                    let tif = match t {
                        Some(t) => super::tif(&t).map_err(err)?,
                        None => TimeInForce::Gtc,
                    };
                    let kind = OrderKind::Limit {
                        price: price(&p)?,
                        tif,
                    };
                    submit(&id, side, base(&q)?, kind)
                },
            )?,
        )?;
    }
    for (name, side) in [("stop_buy", Side::Buy), ("stop_sell", Side::Sell)] {
        g.raw_set(
            name,
            lua.create_function(move |_, (id, q, stop): (String, Value, Value)| {
                let kind = OrderKind::StopMarket {
                    stop: price(&stop)?,
                };
                submit(&id, side, base(&q)?, kind)
            })?,
        )?;
    }
    for (name, side) in [
        ("stop_limit_buy", Side::Buy),
        ("stop_limit_sell", Side::Sell),
    ] {
        g.raw_set(
            name,
            lua.create_function(
                move |_, (id, q, stop, limit): (String, Value, Value, Value)| {
                    let kind = OrderKind::StopLimit {
                        stop: price(&stop)?,
                        limit: price(&limit)?,
                        tif: TimeInForce::Gtc,
                    };
                    submit(&id, side, base(&q)?, kind)
                },
            )?,
        )?;
    }
    Ok(())
}

// ----------------------------------------------------- params & state

/// Refuses a TOML float or datetime anywhere in the params.
fn toml_check(table: &toml::Table) -> Result<(), String> {
    fn value(key: &str, v: &toml::Value) -> Result<(), String> {
        match v {
            toml::Value::Float(_) => Err(format!(
                "`{key}`: write non-integer numbers as strings (\"0.001\"); a TOML float \
                 passes through f64"
            )),
            toml::Value::Datetime(_) => Err(format!("`{key}`: datetimes aren't supported")),
            toml::Value::Array(a) => a.iter().try_for_each(|x| value(key, x)),
            toml::Value::Table(t) => t.iter().try_for_each(|(k, x)| value(k, x)),
            _ => Ok(()),
        }
    }
    table.iter().try_for_each(|(k, v)| value(k, v))
}

/// The params as a Lua table (checked by [`toml_check`] at build).
fn toml_table(lua: &Lua, table: &toml::Table) -> mlua::Result<Table> {
    fn value(lua: &Lua, v: &toml::Value) -> mlua::Result<Value> {
        Ok(match v {
            toml::Value::String(s) => Value::String(lua.create_string(s)?),
            toml::Value::Integer(i) => Value::Integer(*i),
            toml::Value::Boolean(b) => Value::Boolean(*b),
            toml::Value::Array(a) => {
                let t = lua.create_table()?;
                for (i, x) in a.iter().enumerate() {
                    t.raw_seti(i + 1, value(lua, x)?)?;
                }
                Value::Table(t)
            }
            toml::Value::Table(t) => Value::Table(toml_table(lua, t)?),
            toml::Value::Float(_) | toml::Value::Datetime(_) => {
                return Err(err("float or datetime param"));
            }
        })
    }
    let t = lua.create_table()?;
    for (k, v) in table {
        t.raw_set(k.as_str(), value(lua, v)?)?;
    }
    Ok(t)
}

/// `state` as JSON: decimals as `{"$decimal": "…"}`, a table with keys
/// exactly 1..n as a list (an empty table as an empty map), any other
/// table a map with string keys. Floats and other values refused.
fn to_json(v: &Value, depth: usize) -> Result<Json, String> {
    if depth > MAX_DEPTH {
        return Err(format!("nested deeper than {MAX_DEPTH} (a cycle?)"));
    }
    Ok(match v {
        Value::Nil => Json::Null,
        Value::Boolean(b) => Json::Bool(*b),
        Value::Integer(i) => Json::from(*i),
        Value::Number(f) => return Err(format!("a float ({f}); use a decimal")),
        Value::String(s) => Json::String(s.to_str().map_err(|e| e.to_string())?.to_string()),
        Value::UserData(u) => match u.borrow::<Dec>() {
            Ok(d) => serde_json::json!({ DECIMAL_TAG: d.0.to_string() }),
            Err(_) => return Err("a userdata that isn't a decimal".to_owned()),
        },
        Value::Table(t) => {
            let pairs: Vec<(Value, Value)> = t
                .clone()
                .pairs::<Value, Value>()
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?;
            let n = t.raw_len();
            if n > 0 && pairs.len() == n {
                let mut out = Vec::with_capacity(n);
                for i in 1..=n {
                    let x: Value = t.raw_get(i).map_err(|e| e.to_string())?;
                    out.push(to_json(&x, depth + 1)?);
                }
                Json::Array(out)
            } else {
                let mut out = serde_json::Map::new();
                for (k, x) in pairs {
                    let Value::String(k) = k else {
                        return Err(format!(
                            "a table key of type {} (maps take string keys)",
                            k.type_name()
                        ));
                    };
                    let k = k.to_str().map_err(|e| e.to_string())?.to_string();
                    let x = to_json(&x, depth + 1)?;
                    if k == DECIMAL_TAG && pairs_len_is_one(t) {
                        return Err(format!("a map whose only key is {DECIMAL_TAG:?}"));
                    }
                    out.insert(k, x);
                }
                Json::Object(out)
            }
        }
        other => return Err(format!("a {}", other.type_name())),
    })
}

fn pairs_len_is_one(t: &Table) -> bool {
    t.clone().pairs::<Value, Value>().count() == 1
}

/// Inverse of [`to_json`].
fn from_json(lua: &Lua, v: &Json, depth: usize) -> mlua::Result<Value> {
    if depth > MAX_DEPTH {
        return Err(err(format!("state nested deeper than {MAX_DEPTH}")));
    }
    Ok(match v {
        Json::Null => Value::Nil,
        Json::Bool(b) => Value::Boolean(*b),
        Json::Number(n) => Value::Integer(
            n.as_i64()
                .ok_or_else(|| err(format!("number {n} is not an integer")))?,
        ),
        Json::String(s) => Value::String(lua.create_string(s)?),
        Json::Array(a) => {
            let t = lua.create_table()?;
            for (i, x) in a.iter().enumerate() {
                t.raw_seti(i + 1, from_json(lua, x, depth + 1)?)?;
            }
            Value::Table(t)
        }
        Json::Object(o) => {
            if let (1, Some(Json::String(s))) = (o.len(), o.get(DECIMAL_TAG)) {
                let d =
                    Decimal::from_str_exact(s).map_err(|e| err(format!("decimal {s:?}: {e}")))?;
                return Ok(Value::UserData(lua.create_userdata(Dec(d))?));
            }
            let t = lua.create_table()?;
            for (k, x) in o {
                t.raw_set(k.as_str(), from_json(lua, x, depth + 1)?)?;
            }
            Value::Table(t)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::test_support::{btcusdt, candle};
    use crate::{build, driver, names};
    use rust_decimal_macros::dec;
    use serde_json::json;
    use std::path::PathBuf;

    fn script(body: &str) -> PathBuf {
        use std::sync::atomic::AtomicUsize;
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("lua-strategy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("s{}.lua", N.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&path, body).unwrap();
        path
    }

    fn params(path: &std::path::Path, extra: &str) -> Params {
        Params::from_toml(&format!(
            "script = {:?}\n{extra}",
            path.display().to_string()
        ))
        .unwrap()
    }

    fn make(body: &str) -> Box<dyn Strategy> {
        build(NAME, &params(&script(body), "")).unwrap()
    }

    fn ctx() -> Context {
        driver::new(vec![btcusdt()], Params::default(), 50)
    }

    fn bar(s: &mut dyn Strategy, ctx: &mut Context, i: i64, price: &str) -> Vec<Signal> {
        let c = candle(i, price);
        driver::set_now(ctx, c.close_time);
        driver::push_candle(ctx, c.clone());
        let mut out = s.on_candle(ctx, &c);
        out.extend(driver::take_signals(ctx));
        out
    }

    fn btc() -> bot_core::InstrumentId {
        "binance:BTCUSDT".parse().unwrap()
    }

    fn state(s: &dyn Strategy) -> Json {
        s.save_state().unwrap()["state"].clone()
    }

    #[test]
    fn self_registers() {
        assert!(names().contains(&NAME));
    }

    #[test]
    fn build_refuses_bad_scripts_and_params() {
        let p = |body: &str, extra: &str| build(NAME, &params(&script(body), extra));
        assert!(p("function on_candle(ctx, c)", "").is_err(), "syntax");
        assert!(p("local x = 0.5", "").is_err(), "float literal");
        assert!(p("local x = 1e3", "").is_err(), "float literal (exponent)");
        assert!(p("local x = 0x1p4", "").is_err(), "hex float");
        assert!(p("", "fee = 0.001").is_err(), "TOML float");
        let checked =
            script(r#"function check_params(p) if p.n < 1 then error("n must be >= 1") end end"#);
        assert!(build(NAME, &params(&checked, "n = 0")).is_err());
        assert!(build(NAME, &params(&checked, "n = 1")).is_ok());
        // Not floats: strings, comments, ranges, integers, method calls.
        assert!(
            p(
                "-- 0.5 in a comment\n--[[ 1.5\n ]] local s = \"2.5\" .. '3.5' .. [[4.5]]\n\
                 local n = 10 local m = 1 ..2 local t = {}\n local x = t.a",
                ""
            )
            .is_ok()
        );
    }

    #[test]
    fn money_is_exact() {
        let mut s = make(
            r#"function on_candle(ctx, c)
                 state.sum = dec("0.1") + dec("0.2")
                 state.eq = state.sum == dec("0.3")
                 state.mixed = c.close * 3 - 1
                 state.div = dec(1) / 3
                 state.lt = c.close < 101 and 99 < c.close
                 state.str = "p=" .. c.close
               end"#,
        );
        let mut ctx = ctx();
        bar(s.as_mut(), &mut ctx, 0, "100.5");
        assert_eq!(s.fault(), None);
        let st = state(s.as_ref());
        assert_eq!(st["sum"], json!({ "$decimal": "0.3" }));
        assert_eq!(st["eq"], json!(true));
        assert_eq!(st["mixed"], json!({ "$decimal": "300.5" }));
        assert_eq!(
            st["div"],
            json!({ "$decimal": (dec!(1) / dec!(3)).to_string() })
        );
        assert_eq!(st["lt"], json!(true));
        assert_eq!(st["str"], json!("p=100.5"));
    }

    /// A float that arises at run time is refused where it meets money or
    /// state.
    #[test]
    fn runtime_floats_are_refused() {
        for body in [
            "function on_candle(ctx, c) state.x = 1 / 2 end",
            "function on_candle(ctx, c) local x = c.close + 1 / 2 end",
            r#"function on_candle(ctx, c) return market_buy(c.instrument, 3 / 2) end"#,
            "function on_candle(ctx, c) local x = c.close < 7 / 2 end",
        ] {
            let mut s = make(body);
            let mut ctx = ctx();
            assert!(bar(s.as_mut(), &mut ctx, 0, "100").is_empty());
            assert!(s.fault().is_some(), "{body}");
        }
    }

    #[test]
    fn the_sandbox_holds() {
        for body in [
            "function on_start(ctx) io.open('/etc/passwd') end",
            "function on_start(ctx) os.time() end",
            "function on_start(ctx) load('return 1')() end",
            "function on_start(ctx) dofile('/etc/passwd') end",
            "function on_start(ctx) require('os') end",
            "function on_start(ctx) math.random() end",
            "function on_start(ctx) math.sqrt(4) end",
            "function on_start(ctx) string.dump(on_start) end",
            "function on_start(ctx) debug.getinfo(1) end",
            "function on_start(ctx) collectgarbage() end",
            "function on_start(ctx) setmetatable(state, {}) end",
            "function on_start(ctx) counter = 1 end",
        ] {
            let mut s = make(body);
            s.on_start(&mut ctx());
            assert!(s.fault().is_some(), "{body}");
        }
    }

    #[test]
    fn a_runaway_loop_hits_the_budget() {
        let mut s = make("function on_candle(ctx, c) while true do end end");
        let mut ctx = ctx();
        let t = std::time::Instant::now();
        assert!(bar(s.as_mut(), &mut ctx, 0, "100").is_empty());
        assert!(s.fault().unwrap().contains("budget"), "{:?}", s.fault());
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        // A fault is final: later hooks are not called.
        assert!(bar(s.as_mut(), &mut ctx, 1, "100").is_empty());
    }

    #[test]
    fn script_errors_are_faults() {
        for body in [
            r#"function on_candle(ctx, c) error("boom") end"#,
            "function on_candle(ctx, c) return 42 end",
            "function on_candle(ctx, c) return {1} end",
            "function on_candle(ctx, c) state.bar = c end",
            r#"function on_candle(ctx, c) return market_buy(c.instrument, "lots") end"#,
            r#"function on_candle(ctx, c) return market_buy("nonsense", 1) end"#,
            "function on_candle(ctx, c) state.t = {[true] = 1} end",
            "function on_candle(ctx, c) state.t = {[2] = 1} end",
        ] {
            let mut s = make(body);
            let mut ctx = ctx();
            assert!(bar(s.as_mut(), &mut ctx, 0, "100").is_empty(), "{body}");
            assert!(s.fault().is_some(), "{body}");
        }
    }

    #[test]
    fn the_script_sees_the_context() {
        let body = r#"function on_candle(ctx, c)
                 local id = instrument_id("binance:btcusdt")
                 local h = ctx:history(id, 2)
                 state.n = #h
                 state.all = #ctx:history(id)
                 state.first = h[1].close
                 state.now = ctx.now
                 state.ids = ctx.instruments
                 state.flat = ctx:position(id).is_flat
                 state.orders = #ctx:open_orders(id)
                 state.last = ctx:last_candle(id).close_time == c.close_time
                 local inst = ctx:instrument(id)
                 state.lot = inst:round_qty(dec("0.123456789"))
                 state.qty = inst:qty_for(1000, c.close)
                 state.none = ctx:instrument("binance:ETHUSDT") == nil
                 state.param = ctx.params.k
               end"#;
        let mut s = build(NAME, &params(&script(body), "k = 7")).unwrap();
        let mut ctx = ctx();
        for (i, p) in ["100", "101", "102"].into_iter().enumerate() {
            bar(s.as_mut(), &mut ctx, i as i64, p);
        }
        assert_eq!(s.fault(), None);
        let st = state(s.as_ref());
        assert_eq!(st["n"], json!(2));
        assert_eq!(st["all"], json!(3));
        assert_eq!(st["first"], json!({ "$decimal": "101" }));
        assert_eq!(st["now"], json!(ctx.now().unwrap().as_millis()));
        assert_eq!(st["ids"], json!(["binance:BTCUSDT"]));
        assert_eq!(st["flat"], json!(true));
        assert_eq!(st["orders"], json!(0));
        assert_eq!(st["last"], json!(true));
        let inst = btcusdt();
        assert_eq!(
            st["lot"],
            json!({ "$decimal": inst.round_qty(Qty::new(dec!(0.123456789))).get().to_string() })
        );
        assert_eq!(
            st["qty"],
            json!({ "$decimal": inst
                .qty_for(Notional::new(dec!(1000)), Price::new(dec!(102)))
                .unwrap()
                .get()
                .to_string() })
        );
        assert_eq!(st["none"], json!(true));
        assert_eq!(st["param"], json!(7));
    }

    #[test]
    fn the_script_sees_indicators() {
        let mut s = make(
            r#"function on_candle(ctx, c)
                 local v = ctx:indicator("vix")
                 if v == nil then state.none = true return end
                 state.value = v.value
                 state.day = v.day
                 state.hist = #ctx:indicator_history("vix", 5)
               end"#,
        );
        let mut ctx = ctx();
        bar(s.as_mut(), &mut ctx, 0, "100");
        assert_eq!(state(s.as_ref())["none"], json!(true));
        for d in 0..2 {
            driver::push_indicator(
                &mut ctx,
                IndicatorValue::new(bot_core::IndicatorSpec {
                    series: "vix".parse().unwrap(),
                    day: Timestamp::from_millis(d * 86_400_000),
                    value: dec!(20) + Decimal::from(d),
                    known_at: Timestamp::from_millis((d + 2) * 86_400_000),
                })
                .unwrap(),
            );
        }
        bar(s.as_mut(), &mut ctx, 1, "100");
        let st = state(s.as_ref());
        assert_eq!(st["value"], json!({ "$decimal": "21" }));
        assert_eq!(st["day"], json!(86_400_000));
        assert_eq!(st["hist"], json!(2));
        let mut bad = make(r#"function on_candle(ctx, c) ctx:indicator("VIX") end"#);
        bar(bad.as_mut(), &mut ctx, 2, "100");
        assert!(bad.fault().is_some());
    }

    /// Filings, filed items and depegs reach a Lua script, nil / empty /
    /// false before any.
    #[test]
    fn the_script_sees_filings_and_depegs() {
        let mut s = make(
            r#"function on_candle(ctx, c)
                 local id = "binance:btcusdt"
                 local fs = ctx:filings(id)
                 state.n = #fs
                 state.bankrupt = ctx:filed(id, "1.03")
                 state.usdt = ctx:depegged("usdt")
                 state.quote = ctx:quote_depegged(id)
                 if #fs > 0 then
                   local f = fs[#fs]
                   state.last = { form = f.form, items = f.items, accession = f.accession,
                                  accepted_at = f.accepted_at, known_at = f.known_at,
                                  instrument = f.instrument, bk = f:has_item("1.03"),
                                  other = f:has_item("2.02") }
                 end
               end"#,
        );
        let mut ctx = ctx();
        bar(s.as_mut(), &mut ctx, 0, "100");
        assert_eq!(s.fault(), None);
        let st = state(s.as_ref());
        assert_eq!(st["n"], json!(0));
        assert_eq!(st["bankrupt"], Json::Null);
        assert_eq!(
            (st["usdt"].clone(), st["quote"].clone()),
            (json!(false), json!(false))
        );
        driver::push_filing(&mut ctx, super::super::test_filing(1, &["8.01"], 1_000_000));
        driver::push_filing(
            &mut ctx,
            super::super::test_filing(2, &["1.03", "9.01"], 2_000_000),
        );
        driver::set_depegged(&mut ctx, bot_core::Asset::new("USDT").unwrap(), true);
        bar(s.as_mut(), &mut ctx, 1, "100");
        assert_eq!(s.fault(), None);
        let st = state(s.as_ref());
        assert_eq!(st["n"], json!(2));
        assert_eq!(st["bankrupt"], json!(2_000_000));
        assert_eq!(
            (st["usdt"].clone(), st["quote"].clone()),
            (json!(true), json!(true))
        );
        assert_eq!(
            st["last"],
            json!({"form": "8-K", "items": ["1.03", "9.01"], "accession": "0000000001-23-000002",
                   "accepted_at": 1_100_000, "known_at": 2_000_000,
                   "instrument": "binance:BTCUSDT", "bk": true, "other": false})
        );
        let mut bad = make(r#"function on_candle(ctx, c) ctx:depegged("us dt") end"#);
        bar(bad.as_mut(), &mut ctx, 2, "100");
        assert!(bad.fault().is_some());
    }

    #[test]
    fn signal_constructors_build_the_signals_they_name() {
        let mut s = make(
            r#"function on_candle(ctx, c)
                 local id = c.instrument
                 return {
                   market_buy(id, dec("0.5")),
                   market_sell(id, 1),
                   market_buy_quote(id, 100),
                   limit_buy(id, 1, dec("99.5")),
                   limit_sell(id, 1, 101, "ioc"),
                   stop_buy(id, 1, 105),
                   stop_sell(id, 1, 95),
                   stop_limit_buy(id, 1, 105, 106),
                   stop_limit_sell(id, 1, 95, 94),
                   market_reduce(id, "sell", 2),
                   cancel("o-1"),
                   adjust_margin(id, dec("-12.5")),
                 }
               end"#,
        );
        let mut ctx = ctx();
        let got = bar(s.as_mut(), &mut ctx, 0, "100");
        assert_eq!(s.fault(), None);
        let sub = |side, size, kind| Signal::Submit {
            instrument: btc(),
            side,
            size,
            kind,
        };
        let q = |d: Decimal| Size::Base(Qty::new(d));
        let p = |d: Decimal| Price::new(d);
        assert_eq!(
            got,
            vec![
                sub(Side::Buy, q(dec!(0.5)), OrderKind::Market),
                sub(Side::Sell, q(dec!(1)), OrderKind::Market),
                sub(
                    Side::Buy,
                    Size::Quote(Notional::new(dec!(100))),
                    OrderKind::Market
                ),
                sub(
                    Side::Buy,
                    q(dec!(1)),
                    OrderKind::Limit {
                        price: p(dec!(99.5)),
                        tif: TimeInForce::Gtc
                    }
                ),
                sub(
                    Side::Sell,
                    q(dec!(1)),
                    OrderKind::Limit {
                        price: p(dec!(101)),
                        tif: TimeInForce::Ioc
                    }
                ),
                sub(
                    Side::Buy,
                    q(dec!(1)),
                    OrderKind::StopMarket { stop: p(dec!(105)) }
                ),
                sub(
                    Side::Sell,
                    q(dec!(1)),
                    OrderKind::StopMarket { stop: p(dec!(95)) }
                ),
                sub(
                    Side::Buy,
                    q(dec!(1)),
                    OrderKind::StopLimit {
                        stop: p(dec!(105)),
                        limit: p(dec!(106)),
                        tif: TimeInForce::Gtc
                    }
                ),
                sub(
                    Side::Sell,
                    q(dec!(1)),
                    OrderKind::StopLimit {
                        stop: p(dec!(95)),
                        limit: p(dec!(94)),
                        tif: TimeInForce::Gtc
                    }
                ),
                Signal::Reduce {
                    instrument: btc(),
                    side: Side::Sell,
                    qty: Qty::new(dec!(2)),
                    kind: OrderKind::Market
                },
                Signal::Cancel(OrderId::new("o-1").unwrap()),
                Signal::AdjustMargin {
                    instrument: btc(),
                    delta: Notional::new(dec!(-12.5)),
                },
            ]
        );
    }

    #[test]
    fn start_fill_and_rejection_hooks_submit() {
        let mut s = make(
            r#"function on_start(ctx) return market_buy("binance:BTCUSDT", 1) end
               function on_rejected(ctx, sig, reason) state.why = sig.action .. " " .. sig.side .. ": " .. reason end"#,
        );
        let mut ctx = ctx();
        s.on_start(&mut ctx);
        assert_eq!(driver::take_signals(&mut ctx).len(), 1);
        let sig = Signal::Submit {
            instrument: btc(),
            side: Side::Buy,
            size: Size::Base(Qty::new(dec!(1))),
            kind: OrderKind::Market,
        };
        s.on_rejected(&mut ctx, &sig, "too poor");
        assert_eq!(state(s.as_ref())["why"], json!("submit buy: too poor"));
    }

    const COUNTER: &str = r#"
        function on_candle(ctx, c) state.n = (state.n or 0) + 1 state.px = c.close end
        function restore(saved, ctx)
          if saved.n == nil then return "no count" end
          state.n = saved.n state.px = saved.px
        end"#;

    #[test]
    fn state_round_trips_through_restore() {
        let path = script(COUNTER);
        let mut a = build(NAME, &params(&path, "")).unwrap();
        let mut ctx = ctx();
        bar(a.as_mut(), &mut ctx, 0, "100.25");
        bar(a.as_mut(), &mut ctx, 1, "100.5");
        let saved = a.save_state().unwrap();
        let mut b = build(NAME, &params(&path, "")).unwrap();
        b.restore_state(saved.clone(), &ctx).unwrap();
        assert_eq!(b.save_state().unwrap(), saved);
        bar(b.as_mut(), &mut ctx, 2, "101");
        assert_eq!(state(b.as_ref())["n"], json!(3));
        // An edited script refuses the old state.
        let mut c = make(&format!("{COUNTER}\n-- edited"));
        assert!(c.restore_state(saved, &ctx).is_err());
    }

    #[test]
    fn restore_is_all_or_nothing() {
        let path = script(COUNTER);
        let mut a = build(NAME, &params(&path, "")).unwrap();
        let ctx = ctx();
        let saved = a.save_state().unwrap();
        let refused = wrap_state(
            saved["script_sha256"].as_str().unwrap(),
            json!({ "px": "x" }),
        );
        assert!(a.restore_state(refused, &ctx).is_err());
        assert_eq!(state(a.as_ref()), json!({}));
        assert_eq!(a.fault(), None, "a refusal is not a fault");
        let mut plain = make("function on_candle(ctx, c) state.n = 1 end");
        let saved = plain.save_state().unwrap();
        assert!(plain.restore_state(saved, &ctx).is_err(), "no restore hook");
    }

    #[test]
    fn json_keeps_types_exact() {
        let lua = sandbox().unwrap();
        let v = json!({
            "d": { "$decimal": "1.10" }, "i": -3, "s": "x", "b": false,
            "l": [1, { "$decimal": "2.5" }], "m": { "k": null }, "e": {}
        });
        let back = to_json(&from_json(&lua, &v, 0).unwrap(), 0).unwrap();
        // `null` in a map is an absent key in Lua.
        let mut want = v.clone();
        want["m"] = json!({});
        assert_eq!(back, want);
    }

    #[test]
    fn shipped_sma_trend_script_matches_the_builtin_decisions() {
        let path = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../strategies/sma_trend.lua"
        ));
        let common = "coin = \"binance:BTCUSDT\"\nsma_period = 3\nquote_amount = \"1000\"\n\
                      fee = \"0.001\"\nslippage_bps = \"5\"";
        let mut scripted = build(NAME, &params(&path, common)).unwrap();
        let mut native = build("sma_trend", &Params::from_toml(common).unwrap()).unwrap();
        let (mut c1, mut c2) = (ctx(), ctx());
        for (i, p) in ["100", "101", "102", "103", "99", "98", "104"]
            .into_iter()
            .enumerate()
        {
            let a = bar(scripted.as_mut(), &mut c1, i as i64, p);
            let b = bar(native.as_mut(), &mut c2, i as i64, p);
            assert_eq!(scripted.fault(), None);
            assert_eq!(a, b, "bar {i}");
        }
    }
}
