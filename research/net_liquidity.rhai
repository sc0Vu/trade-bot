// net_liquidity: research script behind a published result
// (site/results.json, "net-liquidity-gate"), not an example to run.
// A long-or-flat holding of one coin, gated by Fed net liquidity
// (`net_liquidity`: Fed balance sheet − Treasury General Account − reverse
// repos, $bn, weekly, known 3 days after its Wednesday). The mechanism
// claimed for it: liquidity the Fed adds or drains finds its way into
// risk assets, so hold only while it is growing.
//   mode "hold"   long whenever the gate is open, flat when it shuts
//   mode "trend"  sma_trend (band 0) that may buy only while it is open,
//                 and sells when it shuts
//   gate "none"   always open (the baselines, same code path)
//   gate "change" open while the newest value is above the one `weeks`
//                 releases back
//   gate "mean"   open while the newest value is above the mean of the
//                 newest `weeks` releases
// A missing or stale reading (older than `max_age_days`) shuts the gate.
//
// Params: coin, quote_amount, mode, sma_period (trend), gate, weeks,
// max_age_days; fee, slippage_bps: stated costs, unused.
// Series: --indicators net_liquidity; history_len must exceed weeks.

fn check_params(p) {
    instrument_id(p.coin);
    if parse_decimal(p.quote_amount) <= 0 { throw "quote_amount must be positive"; }
    if p.mode != "hold" && p.mode != "trend" { throw "mode must be hold or trend"; }
    if p.mode == "trend" && (type_of(p.sma_period) != "i64" || p.sma_period < 1) {
        throw "sma_period must be an integer >= 1";
    }
    if p.gate != "none" && p.gate != "change" && p.gate != "mean" {
        throw "gate must be none, change or mean";
    }
    if type_of(p.weeks) != "i64" || p.weeks < 1 { throw "weeks must be an integer >= 1"; }
    if type_of(p.max_age_days) != "i64" || p.max_age_days < 1 {
        throw "max_age_days must be an integer >= 1";
    }
    let fee = parse_decimal(p.fee);
    if fee < 0 || fee >= 1 { throw "fee must be in [0, 1)"; }
    let slip = parse_decimal(p.slippage_bps);
    if slip < 0 || slip >= 10000 { throw "slippage_bps must be in [0, 10000)"; }
}

// true when the gate lets the coin be held.
fn open(ctx, p) {
    if p.gate == "none" { return true; }
    let n = if p.gate == "change" { p.weeks + 1 } else { p.weeks };
    let h = ctx.indicator_history("net_liquidity", n);
    if h.len() < n { return false; }
    let last = h[n - 1];
    if ctx.now - last.day > p.max_age_days * 86400000 { return false; }
    if p.gate == "change" { return last.value > h[0].value; }
    let sum = 0;
    for v in h { sum += v.value; }
    last.value * n > sum
}

fn on_candle(ctx, c) {
    let p = ctx.params;
    let coin = instrument_id(p.coin);
    if c.instrument != coin || ctx.open_orders(coin).len() > 0 { return; }
    let inst = ctx.instrument(coin);
    let units = inst.round_qty(ctx.position(coin).qty);
    let long = inst.market_ok(units, c.close, "sell");
    let ok = open(ctx, p);
    let want = ok;
    let out = !ok;
    if p.mode == "trend" {
        let n = p.sma_period;
        let hist = ctx.history(coin, n);
        if hist.len() < n { return; }
        let sum = 0;
        for b in hist { sum += b.close; }
        want = ok && c.close * n > sum;
        out = !ok || c.close * n < sum;
    }
    if !long && want {
        return market_buy_quote(coin, parse_decimal(p.quote_amount));
    }
    if long && out { return market_sell(coin, units); }
}

// Stateless: decisions come from history, indicators and the books.
fn restore(saved, ctx) {}
